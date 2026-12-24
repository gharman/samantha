/** The chat socket and the terminal client. */

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import test, { type TestContext } from "node:test";

import { act, Host, operation, plan, run, ScriptedModel, sleep, temporaryFolder, type Row } from "./helpers.ts";

const CLI = path.join(import.meta.dirname, "..", "dist", "cli.js");
const PYTHON_SOURCE = path.join(import.meta.dirname, "..", "..", "src");

/** An attached client that reads whole lines. */
class Client {
  readonly socket: net.Socket;
  readonly rows: Row[] = [];

  constructor(t: TestContext, host: Host) {
    this.socket = net.createConnection(host.socket());
    this.socket.on("error", () => {});
    let buffer = "";
    this.socket.on("data", (chunk) => {
      const lines = (buffer + chunk.toString()).split("\n");
      buffer = lines.pop()!;
      this.rows.push(...lines.map((line) => JSON.parse(line) as Row));
    });
    t.after(() => this.socket.destroy());
  }

  async row(index: number): Promise<Row> {
    for (let tries = 0; this.rows.length <= index && tries < 500; tries += 1) await sleep(10);
    return this.rows[index] ?? {};
  }

  send(text: string, more: Row = {}): void {
    this.socket.write(`${JSON.stringify({ type: "command", text, ...more })}\n`);
  }
}

interface Terminal {
  status: number | null;
  stdout: string;
  stderr: string;
}

function terminal(host: { runtime: string }, args: string[], input = "", environment: Row = {}): Promise<Terminal> {
  const child = spawn(process.execPath, [CLI, ...args], {
    env: { PATH: process.env.PATH, XDG_RUNTIME_DIR: host.runtime, HOME: host.runtime, ...environment } as NodeJS.ProcessEnv,
  });
  return collect(child, input);
}

async function collect(child: ReturnType<typeof spawn>, input: string): Promise<Terminal> {
  let [stdout, stderr] = ["", ""];
  child.stdout!.on("data", (chunk: Buffer) => (stdout += chunk.toString()));
  child.stderr!.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  child.stdin!.end(input);
  const status = await new Promise<number | null>((resolve) => child.on("close", resolve));
  return { status, stdout, stderr };
}

test("the chat", { concurrency: true }, async (t) => {
  await t.test("commands: goal, flags, and leaving", async (t) => {
    const model = await new ScriptedModel({
      wake: () => ({ assessment: "bad", actions: [{ type: "flag", flag_id: "", summary: "loss is NaN" }] }),
    }).start(t);
    const host = act(t, "odd/ui.ts", model, { SAMANTHA: "advise" });
    await host.until(/cold-start analysis ready/);
    const client = new Client(t, host);
    const hello = await client.row(0);
    assert.deepEqual([hello.type, hello.mode, hello.pid, hello.model], ["hello", "advise", host.child.pid, "scripted"]);

    client.send("/goal win every game", { persist: true });
    assert.equal((await client.row(1)).reply, "Goal updated: win every game");
    assert.equal(fs.readFileSync(path.join(host.stateFolder(), "goals.md"), "utf8"), "win every game\n");
    // A question that only starts with the word reaches the model.
    client.send("goal of this app?");
    assert.equal((await client.row(2)).reply, "(scripted model) hello");
    assert.match(model.requests.at(-1)!.prompt, /win every game/);

    client.send("/resolve");
    assert.equal((await client.row(3)).reply, "No open flags.");
    client.send("/resolve nothing");
    assert.equal((await client.row(4)).reply, "No such open flag.");
    client.send("bye", { type: "bye" });
    assert.equal((await client.row(5)).reply, "Bye.");
  });

  await t.test("a client that hangs up, or sends rubbish, does not end the chat", async (t) => {
    const model = await new ScriptedModel({ chat: () => "still here" }).start(t);
    const host = act(t, "odd/ui.ts", model, { SAMANTHA: "advise" });
    await host.until(/cold-start analysis ready/);
    const gone = new Client(t, host);
    await gone.row(0);
    gone.send("hello");
    gone.socket.destroy();
    const first = new Client(t, host);
    const second = new Client(t, host);
    await first.row(0);
    first.socket.write('not json\n{"type": "unknown"}\nnull\n');
    second.send("anyone?");
    first.send("me too");
    assert.equal((await second.row(1)).reply, "still here");
    assert.equal((await first.row(1)).reply, "still here");
  });

  await t.test("without a key or in observe mode the reply explains the mode", async (t) => {
    for (const [mode, expected] of [["advise", /Cognition is dormant/], ["observe", /no conversation/]] as const) {
      const host = run(t, "odd/ui.ts", { SAMANTHA: mode });
      await host.until(/attach: samantha/);
      assert.match(String((await host.say("hello")).reply), expected);
    }
  });

  await t.test("the socket is private to the user", async (t) => {
    const host = run(t, "odd/ui.ts", {});
    await host.until(/attach: samantha/);
    await host.say("/goal");
    assert.equal(fs.statSync(host.socket()).mode & 0o777, 0o600);
    assert.equal(fs.statSync(path.dirname(host.socket())).mode & 0o777, 0o700);
  });
});

test("the terminal client", { concurrency: true }, async (t) => {
  await t.test("lists, attaches, talks, and leaves", async (t) => {
    const model = await new ScriptedModel({ chat: () => "Hello from Node." }).start(t);
    const host = act(t, "odd/ui.ts", model, { SAMANTHA: "advise" });
    await host.until(/cold-start analysis ready/);
    const pid = String(host.child.pid);
    assert.equal((await terminal(host, ["--list"])).stdout, `${pid}\n`);
    const talk = await terminal(host, ["--pid", pid], "hi\nbye\n");
    assert.equal(talk.status, 0);
    assert.match(talk.stdout, new RegExp(`^Connected to Samantha in process ${pid}\n`));
    assert.match(talk.stdout, /Mode: advise · Model: scripted/);
    assert.match(talk.stdout, /Hello from Node\.\n[\s\S]*Bye\./);
    const other = await terminal(host, ["--pid", "1"]);
    assert.deepEqual([other.status, /no running Samantha resident/.test(other.stderr)], [2, true]);
  });

  await t.test("Python's client talks to a Node resident", async (t) => {
    if (spawnSync("python3", ["-c", "import sys; sys.exit(sys.version_info < (3, 12))"]).status !== 0) {
      return t.skip("needs Python 3.12");
    }
    const model = await new ScriptedModel({
      plan: () => plan("Slower.", operation("set", "exposed:speed", { value: 1 })),
      chat: () => "It is slower.",
    }).start(t);
    const host = act(t, "odd/ui.ts", model);
    await host.until(/cold-start analysis ready/);
    const client = "from samantha.cli import main; main()";
    const child = spawn("python3", ["-c", client, "--pid", String(host.child.pid)], {
      env: {
        PATH: process.env.PATH, HOME: host.runtime, XDG_RUNTIME_DIR: host.runtime,
        PYTHONPATH: PYTHON_SOURCE, SAMANTHA: "off",
      },
    });
    const { stdout, stderr } = await collect(child, "slower please\nbye\n");
    assert.match(stdout, /✓ set exposed:speed: assignment verified → 1\n\nIt is slower\./, stderr);
    await host.until(/tick speed=1/);
  });

  await t.test("removes sockets of dead processes, and says when nothing listens", async (t) => {
    const runtime = temporaryFolder(t);
    const folder = path.join(runtime, "samantha");
    fs.mkdirSync(folder);
    const dead = spawnSync(process.execPath, ["-e", ""]).pid;
    for (const pid of [dead, process.pid]) {
      fs.writeFileSync(path.join(folder, `${pid}.sock`), "");
      fs.writeFileSync(path.join(folder, `${pid}.pid`), "{}");
    }
    const answer = await terminal({ runtime }, []);
    assert.equal(answer.stdout, `Samantha in process ${process.pid} is no longer running.\n`);
    assert.equal(answer.status, 1);
    assert.deepEqual(fs.readdirSync(folder), []);
    assert.equal((await terminal({ runtime }, ["--list"])).stdout, "");
    assert.equal((await terminal({ runtime }, ["--nonsense"])).status, 2);
  });

  await t.test("continues from memory when the program ends", async (t) => {
    const model = await new ScriptedModel({
      chat: ({ prompt }) =>
        /observed program has ended/.test(prompt)
          ? `(memory) ${/unknown and must not be claimed/.test(prompt)} ${/first words/.test(prompt)}`
          : "alive",
    }).start(t);
    const host = act(t, "odd/ui.ts", model, { SAMANTHA: "advise" });
    await host.until(/cold-start analysis ready/);
    const child = spawn(process.execPath, [CLI], {
      env: {
        PATH: process.env.PATH, XDG_RUNTIME_DIR: host.runtime, HOME: host.runtime,
        SAMANTHA_STATE_DIR: host.state, OPENAI_API_KEY: "test-key", SAMANTHA_BASE_URL: model.url,
      },
    });
    t.after(() => child.kill());
    let output = "";
    child.stdout.on("data", (chunk: Buffer) => (output += chunk.toString()));
    const until = async (pattern: RegExp): Promise<void> => {
      for (let tries = 0; !pattern.test(output); tries += 1) {
        assert.ok(tries < 500, `no ${pattern} in ${output}`);
        await sleep(20);
      }
    };
    child.stdin.write("first words\n");
    await until(/alive\n/);
    host.child.kill("SIGKILL");
    await host.exit();
    child.stdin.write("are you there?\n");
    await until(/detached chat mode/);
    await until(/\(memory\) (true|false) true/);
    child.stdin.write("quit\n");
    child.stdin.end();
    await new Promise((resolve) => child.on("close", resolve));
    const rows = host.journal().filter((row) => row.detached);
    assert.deepEqual(rows.map((row) => row.direction), ["in", "out"]);
  });
});
