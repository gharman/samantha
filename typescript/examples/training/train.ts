/**
 * distill: teach a small student network to imitate a teacher function.
 *
 * There is no dataset. A generator makes synthetic training points on the fly from
 * three regions of the feature space: common, edge, and rare. It fills each batch
 * region by region; a region's share is how often it occurs naturally times its
 * sampling weight, so samplingWeights is how we bias generation to a corner.
 *
 * Training runs in rounds. Each round takes a fixed number of optimizer steps, then
 * measures loss and fidelity (how closely the student tracks the teacher; 1.0 is
 * exact) per region on fixed probe sets, and prints them. The generator reads
 * samplingWeights again at the start of every round, so a change takes effect at the
 * next round.
 */

import * as samantha from "samantha";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";

import { Student } from "./student.ts";

// daemon: goal: every region reaches fidelity 0.95: common, edge, and rare
// daemon: samplingWeights are fair game within 0.1 to 5.0
// daemon: never touch the seed, the teacher, or the probe sets

export type Region = "common" | "edge" | "rare";
export type Point = [number, number];

const REGIONS: Region[] = ["common", "edge", "rare"];
/** How often the world produces each region when generation is not biased. */
const NATURAL_SHARE = { common: 0.7, edge: 0.29, rare: 0.01 };
const TARGET = 0.95; // fidelity target for every region
const TOLERANCE = 0.2; // a probe point with this error counts as 0.61 right
const RARE_CENTER = [0.62, 0.62] as const;
const RARE_RADIUS = 0.3;

/** Multipliers on NATURAL_SHARE. 1 everywhere means unbiased sampling. */
const samplingWeights = { common: 1, edge: 1, rare: 1 };
for (const region of REGIONS) {
  samantha.expose(`samplingWeights.${region}`, samplingWeights, region, { bounds: [0.1, 5] });
}

const fromRareCenter = ([a, b]: Point): number => Math.hypot(a - RARE_CENTER[0], b - RARE_CENTER[1]);

/** The function to learn: a smooth surface, plus a bump in the rare corner. */
function teacher(point: Point): number {
  const [a, b] = point;
  const smooth = Math.sin(2 * a + 0.4) * Math.cos(1.6 * b) + 0.35 * a * b;
  const distance = Math.min(1, fromRareCenter(point) / RARE_RADIUS);
  return smooth + Math.cos((Math.PI / 2) * distance) ** 2;
}

function regionOf(point: Point): Region {
  if (fromRareCenter(point) < RARE_RADIUS) return "rare";
  return Math.max(Math.abs(point[0]), Math.abs(point[1])) > 0.75 ? "edge" : "common";
}

/** Synthetic training points, drawn region by region. */
class Generator {
  private readonly random: () => number;

  constructor(random: () => number) {
    this.random = random;
  }

  points(region: Region, count: number): Point[] {
    const found: Point[] = [];
    while (found.length < count) {
      const point: Point = [this.random() * 2 - 1, this.random() * 2 - 1];
      if (regionOf(point) === region) found.push(point);
    }
    return found;
  }

  /**
   * Points per region in a batch: each region's share, rounded down; common takes the
   * remainder.
   */
  quotas(size: number, weights: Record<Region, number>): Record<Region, number> {
    const share = (region: Region): number => NATURAL_SHARE[region] * weights[region];
    const total = share("common") + share("edge") + share("rare");
    const edge = Math.floor((size * share("edge")) / total);
    const rare = Math.floor((size * share("rare")) / total);
    return { common: size - edge - rare, edge, rare };
  }

  batch(size: number, weights: Record<Region, number>): Point[] {
    const quotas = this.quotas(size, weights);
    return REGIONS.flatMap((region) => this.points(region, quotas[region]));
  }
}

/** Small and seeded, so that a run can be repeated (mulberry32). */
function seeded(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = Math.imul(state ^ (state >>> 15), state | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 32;
  };
}

function evaluate(student: Student, probe: Point[]): { loss: number; fidelity: number } {
  const errors = student.predict(probe).map((value, index) => value - teacher(probe[index]!));
  const mean = (values: number[]): number => values.reduce((a, b) => a + b, 0) / values.length;
  return {
    loss: mean(errors.map((error) => error ** 2)),
    fidelity: mean(errors.map((error) => Math.exp(-0.5 * (error / TOLERANCE) ** 2))),
  };
}

const options = parseArgs({
  options: {
    seed: { type: "string", default: "11" },
    rounds: { type: "string", default: "300" },
    steps: { type: "string", default: "200" },
    batch: { type: "string", default: "96" },
    // The least wall time per round, so that a person can follow along.
    seconds: { type: "string", default: "1" },
  },
}).values;

async function train(): Promise<void> {
  const seed = Number(options.seed);
  const generator = new Generator(seeded(seed));
  const student = new Student([2, 32, 32, 1], 6e-3, seeded(seed + 1));
  // Fixed points per region, never used for training.
  const probes = new Generator(seeded(seed + 1_000_003));
  const probeSets = REGIONS.map((region) => probes.points(region, 1_000));
  let seen = { ...samplingWeights };

  for (let round = 0; round < Number(options.rounds); round += 1) {
    const minimum = sleep(Number(options.seconds) * 1_000);
    const weights = { ...samplingWeights }; // read live, once per round
    const label = `round ${String(round).padStart(3, "0")}`;
    for (const region of REGIONS.filter((name) => weights[name] !== seen[name])) {
      console.log(
        `${label}  samplingWeights.${region} changed live: ` +
          `${seen[region]} to ${weights[region]} (no restart)`,
      );
    }
    seen = weights;
    for (let step = 0; step < Number(options.steps); step += 1) {
      const points = generator.batch(Number(options.batch), weights);
      student.step(points, points.map(teacher));
    }
    const scores = probeSets.map((probe) => evaluate(student, probe));
    const total = REGIONS.reduce((sum, r, index) => sum + NATURAL_SHARE[r] * scores[index]!.loss, 0);
    const show = (metric: "loss" | "fidelity"): string =>
      REGIONS.map((r, index) => `${metric}/${r}: ${scores[index]![metric].toFixed(4)}`).join("  ");
    console.log(`${label}  loss: ${total.toFixed(5)}  ${show("loss")}`);
    console.log(`${label}  ${show("fidelity")}  (target ${TARGET})`);
    await minimum;
  }
}

await train();
