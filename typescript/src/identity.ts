/** Stable project discovery. */

import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";

export interface Project {
  root: string;
  key: string;
}

/** The nearest folder with .git or package.json, and its id. */
export function discoverProject(entry?: string | null): Project {
  const target = realpath(entry ?? process.cwd());
  const start = isFile(target) ? path.dirname(target) : target;
  for (let folder = start; ; folder = path.dirname(folder)) {
    if (
      fs.existsSync(path.join(folder, ".git")) ||
      fs.existsSync(path.join(folder, "package.json"))
    ) {
      return { root: folder, key: projectKey(folder) };
    }
    if (folder === path.dirname(folder)) break;
  }
  return { root: start, key: projectKey(isFile(target) ? target : start) };
}

export function projectKey(target: string): string {
  return createHash("sha256").update(realpath(target)).digest("hex").slice(0, 16);
}

export function realpath(target: string): string {
  try {
    return fs.realpathSync(target);
  } catch {
    return path.resolve(target);
  }
}

export function isFile(target: string): boolean {
  try {
    return fs.statSync(target).isFile();
  } catch {
    return false;
  }
}
