/**
 * Type-level tests. Compiled by test/types.test.mjs with `tsc --noEmit`; the
 * test passes only when this file has exactly zero errors.
 *
 * Every `@ts-expect-error` below is an assertion in both directions: the line
 * must fail to compile, and if it ever starts compiling TypeScript reports
 * "Unused '@ts-expect-error' directive" and the test fails. That is what stops
 * this check rotting into a file that compiles for the wrong reason.
 */
import { init } from "../dist/esm/index.js";
import type { Attrs, LogArgs, TemplateArgs, TemplateParams } from "../dist/esm/index.js";

const { log, setLevel } = init({ service: "checkout" });

/** True only when X and Y are the same type, invariantly. */
type Equal<X, Y> = (<T>() => T extends X ? 1 : 2) extends <T>() => T extends Y ? 1 : 2 ? true : false;
declare function assertType<X, Y>(
  ..._: Equal<X, Y> extends true ? [] : ["type mismatch", X, Y]
): void;

// Placeholder extraction must agree with parseTemplate() in frames.ts.
// The runtime half of each case is asserted in test/types.test.mjs.

assertType<TemplateParams<"user {userId} paid {amountCents}">, "userId" | "amountCents">();
assertType<TemplateParams<"no placeholders here">, never>();
assertType<TemplateParams<"">, never>();
assertType<TemplateParams<"{a}{b}{c}">, "a" | "b" | "c">();
assertType<TemplateParams<"{ userId }">, "userId">(); // names are trimmed
assertType<TemplateParams<"{\tuserId\n}">, "userId">();
assertType<TemplateParams<"literal {{ braces }} only">, never>(); // `{{` escapes
assertType<TemplateParams<"escaped {{x}} and real {y}">, "y">();
assertType<TemplateParams<"{{x}}">, never>();
assertType<TemplateParams<"{a} then an unterminated { brace">, "a">();
assertType<TemplateParams<"trailing {">, never>();
assertType<TemplateParams<"{}">, "">();
// A placeholder closes at the first `}`, so there is no nesting, and a lone `}`
// is text. These are the cases the SDK/agent tokenizer parity test pins.
assertType<TemplateParams<"{a{b}">, "a{b">();
assertType<TemplateParams<"}}{a}">, "a">();
assertType<TemplateParams<"{a}}">, "a">();
assertType<TemplateParams<"a}">, never>();
assertType<TemplateParams<"}">, never>();
assertType<TemplateParams<"{{a}">, never>();
assertType<TemplateParams<"{a}{{b}}{c}">, "a" | "c">();
// A template only known at run time is unchecked, not uncheckable.
assertType<TemplateParams<string>, never>();

// Calls that must compile.

const userId = 1;
const amountCents = 250;
const requestId = "r-1";

log.info("user {userId} paid {amountCents}", { userId, amountCents });
log.trace("user {userId}", { userId });
log.debug("user {userId}", { userId });
log.warn("user {userId}", { userId });
log.error("user {userId}", { userId });
log.fatal("user {userId}", { userId });
log.at(11, "user {userId}", { userId });

// Extra keys are legal: the encoder reads by placeholder name and ignores the rest.
log.info("user {userId}", { userId, unused: true });
// Attributes are a separate bag.
log.info("user {userId}", { userId }, { requestId });
log.info("user {userId}", { userId }, null);
// No placeholders: both trailing parameters stay optional.
log.info("server started");
log.info("server started", { port: 8080 });
log.info("server started", null, { port: 8080 });
// Values are unchecked: anything encodes, including an Error.
log.error("failed {err} after {n}", { err: new Error("boom"), n: 3 });
log.info("v {v}", { v: undefined });
log.info("v {v}", { v: null });
log.info("v {v}", { v: new Uint8Array(4) });
// `{{` is a literal brace, so this template takes no arguments.
log.info("literal {{braces}}");
// A runtime template degrades to unchecked, not to an error.
declare const dynamic: string;
log.info(dynamic);
log.info(dynamic, { anything: 1 });

// Children carry the same checking, at any depth.
const child = log.child({ requestId });
child.info("user {userId}", { userId });
child.child({ tenant: "acme" }).error("user {userId}", { userId });
assertType<typeof child, typeof log>();

// Guards and the level control.
const enabled: boolean = log.isEnabled("debug");
const alsoEnabled: boolean = log.isEnabled(5);
const level: number = log.level;
setLevel("warn");
setLevel(13);
void enabled;
void alsoEnabled;
void level;

// The exported helper types are usable from application code.
type Args = TemplateArgs<"user {userId}">;
const explicit: Args = { userId: 1 };
log.info("user {userId}", explicit);
assertType<LogArgs<"no params">, [args?: Attrs | null, attrs?: Attrs | null]>();

// Calls that must NOT compile. Each of these is a bug the types now catch.

// @ts-expect-error a placeholder has no value
log.info("user {userId} paid {amountCents}", { amountCents });
// @ts-expect-error the key is misspelled
log.info("user {userId}", { userID: 1 });
// @ts-expect-error the values were forgotten entirely
log.info("user {userId}");
// @ts-expect-error attributes are not arguments
log.info("user {userId}", {}, { userId });
// @ts-expect-error the same check applies to every level
log.error("charge failed {code}", { status: 402 });
// @ts-expect-error and to at()
log.at(17, "charge failed {code}", { status: 402 });
// @ts-expect-error and through a child logger
child.info("user {userId}", { user: 1 });
// @ts-expect-error a level name that does not exist
setLevel("verbose");
// @ts-expect-error child() takes fields, not a template
log.child("requestId");
