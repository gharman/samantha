/** Ends in the way that the first argument names. */

import * as samantha from "../../../dist/index.js";

samantha.event("a note from the host");
console.log("score=1");
const [, , how] = process.argv;
if (how === "exit") process.exit(3);
if (how === "throw") {
  setTimeout(() => {
    throw new Error("host bug");
  }, 1_000);
}
if (how === "cluster") {
  const { default: cluster } = await import("node:cluster");
  if (cluster.isPrimary) cluster.fork();
  else {
    console.log("cluster worker ran");
    cluster.worker!.disconnect();
  }
}
if (how === "spawn") {
  const { spawnSync } = await import("node:child_process");
  const { Worker } = await import("node:worker_threads");
  const child = spawnSync(process.execPath, [import.meta.filename, "leaf"], { encoding: "utf8" });
  process.stdout.write(`child: ${child.stdout}${child.stderr}`);
  const worker = new Worker(import.meta.filename, { argv: ["leaf"] });
  worker.on("exit", () => console.log("worker done"));
}
