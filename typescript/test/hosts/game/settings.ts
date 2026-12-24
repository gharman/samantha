/** Settings that other modules read. */

export const settings = { gravity: 9.8, title: "game" };
export let volume = 5;

export function setVolume(value: number): void {
  volume = value;
}
