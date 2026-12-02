#!/usr/bin/env node
/**
 * Dual CJS + ESM build. Two tsc passes into dist/cjs and dist/esm, each with a
 * package.json marker so Node reads the right module format regardless of the
 * package "type" field. No bundler, no runtime dependencies.
 */
import { execFileSync } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const tsc = join(root, "node_modules", ".bin", process.platform === "win32" ? "tsc.cmd" : "tsc");

rmSync(join(root, "dist"), { recursive: true, force: true });

for (const project of ["tsconfig.esm.json", "tsconfig.cjs.json"]) {
  execFileSync(tsc, ["-p", project], { cwd: root, stdio: "inherit" });
}

mkdirSync(join(root, "dist", "esm"), { recursive: true });
mkdirSync(join(root, "dist", "cjs"), { recursive: true });
writeFileSync(join(root, "dist", "esm", "package.json"), JSON.stringify({ type: "module" }, null, 2) + "\n");
writeFileSync(join(root, "dist", "cjs", "package.json"), JSON.stringify({ type: "commonjs" }, null, 2) + "\n");

console.log("built dist/esm (ESM + types) and dist/cjs (CommonJS)");
