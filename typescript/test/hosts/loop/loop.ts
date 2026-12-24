/** A training-like loop that never returns to the event loop. */

import * as samantha from "../../../dist/index.js";

const config = { weight: 1 };
samantha.expose("weight", config, "weight", { bounds: [0, 10] });

let rate = 1; // reassigned nowhere in this source: V8 may treat it as a constant

function work(x: number): number {
  return Math.sin(x) * rate;
}

const end = Date.now() + Number(process.env.LOOP_SECONDS ?? 20) * 1000;
let sum = 0;
let last = "";
for (let step = 0; Date.now() < end; step += 1) {
  for (let index = 0; index < 10_000; index += 1) sum += work(index);
  const now = `state weight=${config.weight} rate=${rate} hot=${work(Math.PI / 2)}`;
  if (now !== last) process.stdout.write(`${now}\n`);
  last = now;
}
process.stdout.write(`finished ${Number.isFinite(sum)}\n`);
