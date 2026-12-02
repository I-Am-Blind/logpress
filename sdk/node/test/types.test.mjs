// The type checker is a second implementation of the template grammar.
//
// `parseTemplate` reads placeholders at run time; `TemplateParams<S>` reads
// them at compile time. The table below is checked against both: the
// runtime parser here, and the type-level parser in typecheck/fixture.ts,
// case for case. The fixture's `must compile` half guards against a type
// change that breaks checking without producing a compile error.
import test from "node:test";
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { execFile } from "node:child_process";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { parseTemplate, MAX_PARAMS } from "../dist/esm/internal.js";

const execFileAsync = promisify(execFile);
const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "..");

/** Every case here also appears in typecheck/fixture.ts as an assertType. */
const GRAMMAR = [
  ["user {userId} paid {amountCents}", ["userId", "amountCents"]],
  ["no placeholders here", []],
  ["", []],
  ["{a}{b}{c}", ["a", "b", "c"]],
  ["{ userId }", ["userId"]],
  ["{\tuserId\n}", ["userId"]],
  ["literal {{ braces }} only", []],
  ["escaped {{x}} and real {y}", ["y"]],
  ["{{x}}", []],
  ["{a} then an unterminated { brace", ["a"]],
  ["trailing {", []],
  ["{}", [""]],
  // Adversarial cases: a placeholder closes at the *first* `}`, so nesting
  // is not a thing, and a lone `}` is text.
  ["{a{b}", ["a{b"]],
  ["}}{a}", ["a"]],
  ["{a}}", ["a"]],
  ["a}", []],
  ["}", []],
  ["{{a}", []],
  ["{a}{{b}}{c}", ["a", "c"]],
];

test("the runtime parser agrees with the table the types are checked against", () => {
  for (const [template, expected] of GRAMMAR) {
    assert.deepEqual(
      parseTemplate(template, MAX_PARAMS),
      expected,
      `parseTemplate disagrees for ${JSON.stringify(template)}`,
    );
  }
});

test("the type fixture compiles: placeholder names are checked against the args", async (t) => {
  const tsc = join(root, "node_modules", ".bin", process.platform === "win32" ? "tsc.cmd" : "tsc");
  if (!existsSync(tsc)) {
    t.skip("typescript is not installed");
    return;
  }
  if (!existsSync(join(root, "dist", "esm", "index.d.ts"))) {
    t.skip("dist/ has not been built");
    return;
  }
  try {
    await execFileAsync(tsc, ["-p", join("typecheck", "tsconfig.json")], {
      cwd: root,
      maxBuffer: 8 * 1024 * 1024,
    });
  } catch (err) {
    // tsc reports both failures here: a `must compile` line that stopped
    // compiling, or a `must not compile` line whose `@ts-expect-error` went unused.
    assert.fail(`typecheck/fixture.ts does not type check:\n${err.stdout || err.message}`);
  }
});
