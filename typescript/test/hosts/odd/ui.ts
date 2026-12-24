/** A host that shows Samantha's messages itself, and gives her a knob and a goal. */

import * as samantha from "../../../dist/index.js";

let speed = 3; // no object holds it, so it is declared with functions
samantha.expose("speed", {
  get: () => speed,
  set: (value: number) => {
    speed = value;
  },
  bounds: [1, 9],
});
samantha.goal("the player has fun");
samantha.onMessage(({ kind, text }) => console.log(`UI ${kind}: ${text}`));
const timer = setInterval(() => {
  console.log(`tick speed=${speed}`);
}, 50);
setTimeout(() => clearInterval(timer), 20_000).unref();
