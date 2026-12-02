// The SDK and the agent both implement docs/WIRE.md, with no shared header
// across the language boundary, so this test reads the Rust constant
// directly from source. A mismatch is serious: the agent rejects the
// handshake, and the SDK silently buffers into a socket nobody reads.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "..", "..", "..");

function readRustConst(file, name) {
  const src = readFileSync(resolve(repoRoot, file), "utf8");
  // `pub` is optional: `MIN_PROTOCOL_VERSION` is private to the crate that
  // enforces it, but the SDK and the agent still have to agree on the number.
  const m = src.match(new RegExp(`(?:pub )?const ${name}\\s*:\\s*\\w+\\s*=\\s*([^;]+);`));
  assert.ok(m, `${name} not found in ${file}; the parity test needs updating`);
  // Rust writes sizes as products and shifts (`16 * 1024 * 1024`), so the
  // value is evaluated, not parsed as one integer; anything outside that
  // grammar fails loudly instead of silently misreading the constant.
  const expr = m[1].replace(/_/g, "").trim();
  assert.match(
    expr,
    /^\d+(\s*(\*|<<)\s*\d+)*$/,
    `cannot evaluate ${name} = ${expr}; extend readRustConst`,
  );
  const tokens = expr.split(/\s*(\*|<<)\s*/);
  let acc = Number(tokens[0]);
  for (let i = 1; i < tokens.length; i += 2) {
    const rhs = Number(tokens[i + 1]);
    acc = tokens[i] === "*" ? acc * rhs : acc << rhs;
  }
  return acc;
}

test("the SDK speaks a protocol version the agent accepts", async () => {
  const { PROTOCOL_VERSION } = await import("../dist/esm/wire.js");
  const max = readRustConst("crates/wire/src/proto.rs", "PROTOCOL_VERSION");
  const min = readRustConst("crates/wire/src/proto.rs", "MIN_PROTOCOL_VERSION");
  assert.ok(
    PROTOCOL_VERSION >= min && PROTOCOL_VERSION <= max,
    `SDK sends protocol ${PROTOCOL_VERSION}, agent accepts ${min}..=${max}. ` +
      `The agent closes a connection whose HELLO declares a version it does not ` +
      `implement, so every log would be silently dropped.`,
  );
});

// The agent accepts a *range* because forwarding (version 4) must not
// orphan deployed SDKs; the range is pinned here instead of left to drift.
test("the agent still accepts the version the SDK actually sends", async () => {
  const { PROTOCOL_VERSION } = await import("../dist/esm/wire.js");
  const min = readRustConst("crates/wire/src/proto.rs", "MIN_PROTOCOL_VERSION");
  assert.ok(
    min <= PROTOCOL_VERSION,
    `the agent's floor rose to ${min}, above the ${PROTOCOL_VERSION} this SDK sends. ` +
      `Raising the floor drops support for every client at or below it.`,
  );
});

test("the SDK's frame size cap matches the agent's", async () => {
  const { MAX_FRAME_LEN } = await import("../dist/esm/wire.js");
  const agent = readRustConst("crates/wire/src/proto.rs", "MAX_FRAME_LEN");
  assert.equal(
    MAX_FRAME_LEN,
    agent,
    "a frame the SDK is willing to send must be one the agent is willing to buffer",
  );
});

// The `{placeholder}` grammar is the other half of parity: the SDK decides
// how many arguments a record carries, and the agent decides where they
// land. The vectors live once, next to the Rust tokenizer, and are read
// from source here, the same trade as readRustConst's: reading Rust from
// JavaScript is ugly, but it is the only check across the language boundary.
function readRustVectors(file, name) {
  const src = readFileSync(resolve(repoRoot, file), "utf8");
  const decl = src.indexOf(`const ${name}`);
  assert.ok(decl >= 0, `${name} not found in ${file}; the parity test needs updating`);
  const open = src.indexOf("&[", src.indexOf("=", decl));
  const close = src.slice(open).search(/\n\s*\];/);
  assert.ok(open >= 0 && close >= 0, `cannot find the body of ${name} in ${file}`);
  const body = src.slice(open + 2, open + close);

  // Rust string escapes are not interpreted here; a Rust-side test keeps the
  // vectors escape-free, so anything unexpected fails loudly, not silently.
  const plain = (s) => {
    assert.ok(!s.includes("\\"), `escape in ${JSON.stringify(s)}; extend readRustVectors`);
    return s;
  };
  const rows = [];
  for (const m of body.matchAll(/\(\s*"([^"]*)"\s*,\s*&\[([^\]]*)\]\s*\)/g)) {
    const names = [...m[2].matchAll(/"([^"]*)"/g)].map((n) => plain(n[1]));
    rows.push([plain(m[1]), names]);
  }
  assert.ok(rows.length >= 10, `only ${rows.length} vectors read from ${name}; the format changed`);
  return rows;
}

test("the SDK and the agent tokenize templates identically", async () => {
  const { parseTemplate } = await import("../dist/esm/frames.js");
  const { MAX_PARAMS } = await import("../dist/esm/internal.js");
  const vectors = readRustVectors("crates/codec/src/template.rs", "PARITY_VECTORS");
  for (const [template, names] of vectors) {
    // The agent reports names raw; the SDK trims them, since they are the
    // argument keys. Everything else, placeholder count and where they split
    // the text, must match exactly, or values land in the wrong holes.
    assert.deepEqual(
      parseTemplate(template, MAX_PARAMS),
      names.map((n) => n.trim()),
      `${JSON.stringify(template)} is read differently by the two implementations; ` +
        `the argument count decides arity and the agent drops records that disagree`,
    );
  }
});

test("the wire spec documents the version both sides implement", async () => {
  const { PROTOCOL_VERSION } = await import("../dist/esm/wire.js");
  const spec = readFileSync(resolve(repoRoot, "docs/WIRE.md"), "utf8");
  assert.match(
    spec,
    new RegExp(`[Vv]ersion\\s+${PROTOCOL_VERSION}\\b`),
    "docs/WIRE.md does not mention the version the code implements",
  );
});
