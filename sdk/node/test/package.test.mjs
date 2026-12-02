import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { MockAgent, waitFor } from "../testkit/mock-agent.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.join(here, "..");
const require = createRequire(import.meta.url);

test("the CommonJS build works and talks to the agent", async () => {
  const agent = await MockAgent.start();
  const { init } = require(path.join(root, "dist", "cjs", "index.js"));
  const client = init({
    service: "cjs-service",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("from cjs {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.equal(agent.conn.hello.service, "cjs-service");
    assert.equal(agent.allRecords[0].template, "from cjs {n}");
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("the ESM build works and talks to the agent", async () => {
  const agent = await MockAgent.start();
  const { init } = await import(path.join(root, "dist", "esm", "index.js"));
  const client = init({
    service: "esm-service",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("from esm {n}", { n: 2 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.equal(agent.conn.hello.service, "esm-service");
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("the package ships types and both module formats", () => {
  const pkg = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));
  assert.deepEqual(Object.keys(pkg.dependencies ?? {}), [], "zero runtime dependencies");
  for (const rel of [
    pkg.exports["."].types,
    pkg.exports["."].import,
    pkg.exports["."].require,
    pkg.exports["./internal"].import,
    pkg.exports["./internal"].require,
  ]) {
    assert.ok(fs.existsSync(path.join(root, rel)), `${rel} exists`);
  }
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, "dist", "esm", "package.json"), "utf8")).type, "module");
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, "dist", "cjs", "package.json"), "utf8")).type, "commonjs");
  const dts = fs.readFileSync(path.join(root, "dist", "esm", "index.d.ts"), "utf8");
  assert.match(dts, /export declare function init/);
});

test("endpoint resolution: option beats env beats the default path", async () => {
  const { resolveEndpoint, parseEndpoint, DEFAULT_SOCKET_PATH } = await import(
    path.join(root, "dist", "esm", "internal.js")
  );
  const saved = process.env.LOGPRESS_ENDPOINT;
  try {
    delete process.env.LOGPRESS_ENDPOINT;
    assert.equal(resolveEndpoint().label, `unix:${DEFAULT_SOCKET_PATH}`);
    assert.equal(DEFAULT_SOCKET_PATH, process.platform === "win32" ? "\\\\.\\pipe\\logpress" : "/tmp/logpress.sock");

    process.env.LOGPRESS_ENDPOINT = "tcp:example.test:9999";
    assert.deepEqual(resolveEndpoint(), {
      kind: "tcp",
      host: "example.test",
      port: 9999,
      label: "tcp:example.test:9999",
    });
    assert.equal(resolveEndpoint("unix:/tmp/opt.sock").label, "unix:/tmp/opt.sock");

    // A malformed override degrades to the default instead of throwing.
    process.env.LOGPRESS_ENDPOINT = "nonsense";
    assert.equal(resolveEndpoint().label, `unix:${DEFAULT_SOCKET_PATH}`);
    assert.equal(parseEndpoint("tcp:host:notaport"), null);
    assert.equal(parseEndpoint("unix:"), null);
    assert.deepEqual(parseEndpoint("tcp:[::1]:4317"), {
      kind: "tcp",
      host: "::1",
      port: 4317,
      label: "tcp:::1:4317",
    });
  } finally {
    if (saved === undefined) delete process.env.LOGPRESS_ENDPOINT;
    else process.env.LOGPRESS_ENDPOINT = saved;
  }
});
