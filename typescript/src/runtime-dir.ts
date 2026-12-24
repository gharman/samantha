/** Where residents of this user put their chat sockets, in every language. */

import path from "node:path";

export function runtimeDir(): string {
  const fallback = `/tmp/samantha-${process.getuid?.() ?? 0}/samantha`;
  const configured = process.env.XDG_RUNTIME_DIR;
  if (!configured) return fallback;
  const candidate = path.join(configured, "samantha");
  // "<pid>.sock" must fit the AF_UNIX path limit (104 bytes on macOS).
  const longest = Buffer.byteLength(path.join(candidate, "4294967295.sock"));
  return longest > 100 ? fallback : candidate;
}
