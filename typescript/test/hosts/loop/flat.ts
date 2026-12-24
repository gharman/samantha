/** A script with no function of its own, in a hot loop. */

import "../../../dist/index.js";

const config = { weight: 1 };
let rate = 1;
let last = "";
let sum = 0;
const end = Date.now() + Number(process.env.LOOP_SECONDS ?? 20) * 1000;
for (let step = 0; step % 1_000_000 || Date.now() < end; step += 1) {
  sum += rate;
  if (step % 1_000_000) continue;
  const now = `state weight=${config.weight} rate=${rate}`;
  if (now !== last) process.stdout.write(`${now} ${sum > 0}\n`);
  last = now;
}
