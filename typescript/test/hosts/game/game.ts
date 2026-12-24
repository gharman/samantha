/** A small game loop that prints its state when it changes. */

import "../../../dist/index.js";
import { settings, volume, setVolume } from "./settings.ts";

// daemon: goal: the player has fun
// daemon: never touch the title

const LIMIT = 100;
let odds = 60; // not exported, and nothing outside this module can assign it
let untouched = 7; // never assigned again in this source

class Alien {
  static speed = 13;
  position = 0;
  private lives = 3;
  move(): number {
    this.position += Alien.speed;
    return this.lives;
  }
}

const aliens = [new Alien(), new Alien()];

export function reset(): void {
  odds = 60;
  setVolume(5);
}

function describe(prefix: string, { shout = false } = {}): string {
  const text = `${prefix} odds=${odds} untouched=${untouched} speed=${Alien.speed}`;
  return shout ? text.toUpperCase() : text;
}

async function main(): Promise<void> {
  const local = { depth: 3 };
  let last = "";
  const seconds = Number(process.env.GAME_SECONDS ?? 20);
  const end = Date.now() + seconds * 1000;
  while (Date.now() < end) {
    for (const alien of aliens) alien.move();
    const now =
      describe("state") +
      ` gravity=${settings.gravity} volume=${volume} depth=${local.depth} limit=${LIMIT}`;
    if (now !== last) console.log(now);
    last = now;
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

await main();
