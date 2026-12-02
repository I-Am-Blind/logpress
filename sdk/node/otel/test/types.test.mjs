// The compile-time half of the surface, and the grammar all three
// implementations of it have to agree on.
//
// Three, not two: the placeholder scan exists in
// `crates/codec/src/template.rs` (which logpress uses to re-render
// `{OriginalFormat}`), in `sdk/node/src/frames.ts`, and here. The Rust one
// owns the definition, so its own test vectors are read out of the source
// and replayed here.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "..");
const repoRoot = resolve(root, "..", "..", "..");
const nativeTypes = resolve(root, "..", "dist", "esm", "index.d.ts");

test("the type fixtures compile, including parity with @logpress/node", async (t) => {
  const tsc = join(root, "node_modules", ".bin", process.platform === "win32" ? "tsc.cmd" : "tsc");
  if (!existsSync(tsc)) {
    t.skip("typescript is not installed");
    return;
  }
  if (!existsSync(join(root, "dist", "esm", "index.d.ts"))) {
    t.skip("dist/ has not been built");
    return;
  }
  if (!existsSync(nativeTypes)) {
    t.skip(`@logpress/node is not built at ${nativeTypes}; run npm run build in sdk/node`);
    return;
  }
  try {
    await execFileAsync(tsc, ["-p", join("typecheck", "tsconfig.json")], {
      cwd: root,
      maxBuffer: 8 * 1024 * 1024,
    });
  } catch (err) {
    // tsc reports both halves: a `must compile` line that stopped compiling,
    // and an "Unused '@ts-expect-error' directive" for a `must not compile`
    // line that started.
    assert.fail(`the typecheck fixtures do not type check:\n${err.stdout || err.message}`);
  }
});

test("this package and the agent tokenize templates identically", async () => {
  const { compileTemplate } = await import("../dist/esm/template.js");
  const vectors = readRustVectors("crates/codec/src/template.rs", "PARITY_VECTORS");
  for (const [template, names] of vectors) {
    // The agent reports names raw; they are trimmed here, since they are the
    // keys the argument object is read by. Everything else, placeholder count
    // and where they split the text, must match, or logpress re-renders
    // `{OriginalFormat}` into a different line and declines the fast path.
    assert.deepEqual(
      compileTemplate(template).names,
      names.map((n) => n.trim()),
      `${JSON.stringify(template)} is read differently by the two implementations`,
    );
  }
});

test("rendering a vector reproduces what the agent would render", async () => {
  const { compileTemplate, renderTemplate, toWire } = await import("../dist/esm/template.js");
  const vectors = readRustVectors("crates/codec/src/template.rs", "PARITY_VECTORS");
  for (const [template] of vectors) {
    const compiled = compileTemplate(template);
    const values = compiled.names.map((_, i) => toWire(i));
    const rendered = renderTemplate(compiled, values);
    // Every literal character of the template survives, escapes collapsed to
    // the single brace they stand for, and each hole is replaced exactly once.
    assert.equal(
      rendered,
      referenceRender(template, values),
      `${JSON.stringify(template)} renders differently from the reference scan`,
    );
  }
});

/** The Rust scan, transcribed: the third opinion these tests exist to compare. */
function referenceRender(template, values) {
  let out = "";
  let i = 0;
  let hole = 0;
  while (i < template.length) {
    if (template[i] === "{" && template[i + 1] === "{") {
      out += "{";
      i += 2;
    } else if (template[i] === "}" && template[i + 1] === "}") {
      out += "}";
      i += 2;
    } else if (template[i] === "{") {
      const close = template.indexOf("}", i + 1);
      if (close < 0) {
        out += template.slice(i);
        break;
      }
      out += String(values[hole++]);
      i = close + 1;
    } else {
      out += template[i];
      i++;
    }
  }
  return out;
}

function readRustVectors(file, name) {
  const src = readFileSync(resolve(repoRoot, file), "utf8");
  const decl = src.indexOf(`const ${name}`);
  assert.ok(decl >= 0, `${name} not found in ${file}; this parity test needs updating`);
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
