// The package as it would be installed.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "..");
const pkg = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));

test("the package ships types and both module formats", () => {
  for (const rel of [pkg.exports["."].types, pkg.exports["."].import, pkg.exports["."].require]) {
    assert.ok(fs.existsSync(path.join(root, rel)), `${rel} exists`);
  }
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, "dist", "esm", "package.json"), "utf8")).type, "module");
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, "dist", "cjs", "package.json"), "utf8")).type, "commonjs");
  const dts = fs.readFileSync(path.join(root, "dist", "esm", "index.d.ts"), "utf8");
  assert.match(dts, /export declare function init/);
});

test("one install is enough: everything it needs is a dependency", () => {
  // A distro installs with one `npm install`. A peer or optional dependency
  // would make that two, and the second one is the one nobody runs.
  const required = [
    "@opentelemetry/api",
    "@opentelemetry/api-logs",
    "@opentelemetry/auto-instrumentations-node",
    "@opentelemetry/exporter-logs-otlp-proto",
    "@opentelemetry/exporter-trace-otlp-proto",
    "@opentelemetry/sdk-logs",
    "@opentelemetry/sdk-trace-node",
  ];
  for (const name of required) {
    assert.ok(pkg.dependencies[name], `${name} is a dependency, not a peer`);
  }
  assert.equal(pkg.peerDependencies, undefined, "nothing is left for the user to install");
  assert.equal(pkg.optionalDependencies, undefined);
});

test("the ESM build loads and exports the surface", async () => {
  const mod = await import(path.join(root, "dist", "esm", "index.js"));
  assert.equal(typeof mod.init, "function");
  assert.equal(typeof mod.default.init, "function");
  assert.equal(mod.DEFAULT_ENDPOINT, "http://localhost:4318");
  assert.equal(mod.ANOMALY_CLASS, "logpress.anomaly.class");
  assert.equal(mod.ORIGINAL_FORMAT, "{OriginalFormat}");
  assert.deepEqual(
    [mod.SEV_TRACE, mod.SEV_DEBUG, mod.SEV_INFO, mod.SEV_WARN, mod.SEV_ERROR, mod.SEV_FATAL],
    [1, 5, 9, 13, 17, 21],
  );
});

test("the CommonJS build loads and exports the same surface", () => {
  const require_ = createRequire(import.meta.url);
  const mod = require_(path.join(root, "dist", "cjs", "index.js"));
  assert.equal(typeof mod.init, "function");
  assert.equal(mod.ANOMALY_CLASS, "logpress.anomaly.class");
});

test("the reported version is the package's version", async () => {
  const mod = await import(path.join(root, "dist", "esm", "index.js"));
  assert.equal(mod.VERSION, pkg.version, "VERSION travels as a resource attribute on every record");
});

test("the reserved attribute contract is documented where the agent side will look", () => {
  const doc = path.resolve(root, "..", "..", "..", "docs", "ANOMALY-ATTRIBUTES.md");
  assert.ok(fs.existsSync(doc), `${doc} exists`);
  const text = fs.readFileSync(doc, "utf8");
  // The document is normative for a detector built on the other side of the
  // wire, so every key this package can emit has to appear in it.
  for (const key of [
    "logpress.anomaly.class",
    "logpress.anomaly.name",
    "logpress.anomaly.held",
    "logpress.anomaly.value",
  ]) {
    assert.ok(text.includes(key), `${key} is documented`);
  }
  for (const value of ["invariant", "checkpoint", "baseline"]) {
    assert.ok(text.includes(value), `the ${value} class is documented`);
  }
});
