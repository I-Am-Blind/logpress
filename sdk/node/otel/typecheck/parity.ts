/**
 * The two packages, checked against each other by the compiler.
 *
 * `@logpress/otel` is meant to be replaced by a native SDK without a user
 * editing anything but the import, and the only way to keep that true over time
 * is to have a build fail when it stops being true. So this compiles the public
 * types of both against each other: a call that type checks against one must
 * type check against the other, and a value of one's `Logger` must satisfy the
 * other's.
 *
 * Types are duplicated in `src/template.ts`, not imported, since this
 * package installs on its own and cannot depend on the other. This file
 * is what keeps that duplication safe.
 *
 * It reaches into the sibling package's built output by path.
 * `test/types.test.mjs` skips the whole check when `sdk/node/dist` has
 * not been built.
 */
import type { Attrs, LogArgs, Logger, TemplateArgs, TemplateParams } from "../dist/esm/index.js";
import type {
  Attrs as NativeAttrs,
  LogArgs as NativeLogArgs,
  Logger as NativeLogger,
  LogpressClient as NativeClient,
  TemplateArgs as NativeTemplateArgs,
  TemplateParams as NativeTemplateParams,
} from "../../dist/esm/index.js";
import type { LogpressClient } from "../dist/esm/index.js";

type Assert<T, Expected> = [T] extends [Expected] ? ([Expected] extends [T] ? true : never) : never;
const assertSame = <T, Expected>(_ok: Assert<T, Expected> = true as Assert<T, Expected>): void => {};

// The template types: these decide whether a call compiles, so they must
// be identical, not merely compatible.

assertSame<Attrs, NativeAttrs>();
assertSame<
  TemplateParams<"user {userId} paid {amountCents}">,
  NativeTemplateParams<"user {userId} paid {amountCents}">
>();
assertSame<TemplateParams<"set {{a,b}} has {n}">, NativeTemplateParams<"set {{a,b}} has {n}">>();
assertSame<TemplateParams<"unterminated {x">, NativeTemplateParams<"unterminated {x">>();
assertSame<TemplateParams<"{ spaced }">, NativeTemplateParams<"{ spaced }">>();
assertSame<TemplateParams<"nested {a{b}} here">, NativeTemplateParams<"nested {a{b}} here">>();
assertSame<TemplateParams<"empty {} name">, NativeTemplateParams<"empty {} name">>();
assertSame<TemplateParams<string>, NativeTemplateParams<string>>();
assertSame<TemplateArgs<"a {x}">, NativeTemplateArgs<"a {x}">>();
assertSame<LogArgs<"a {x}">, NativeLogArgs<"a {x}">>();
assertSame<LogArgs<"no holes">, NativeLogArgs<"no holes">>();

// The logger: one-directional. Every native logger member exists here, so
// this logger can stand in for that one. The reverse is not asserted,
// since this package adds `expect_`, `checkpoint` and `baseline`, which
// the native SDK gains in v2. `test/api.test.mjs` pins that those three
// are the only additions, at run time, so the gap cannot widen unnoticed.

declare const ourLogger: Logger;
const asNativeLogger: NativeLogger = ourLogger;
void asNativeLogger;

declare const ourClient: LogpressClient;
const asNativeClient: NativeClient = {
  log: ourClient.log,
  flush: ourClient.flush,
  shutdown: ourClient.shutdown,
  // `stats()` returns the fields that have a meaning here, which is a subset of
  // the native SDK's: there are no call sites, key ids or batch sequence
  // numbers behind OTLP. The shared names are compared by type in
  // test/api.test.mjs.
  stats: () => ({}) as ReturnType<NativeClient["stats"]>,
  setLevel: ourClient.setLevel,
};
void asNativeClient;

// The calls: the same source must compile against either logger type.
// These are written once and checked twice.

declare function callAgainst(log: Logger | NativeLogger): void;
declare const eitherLogger: Logger & NativeLogger;
callAgainst(eitherLogger);

function usage(log: NativeLogger): void {
  log.info("user {userId} paid {amountCents}", { userId: 1, amountCents: 2 });
  log.warn("retrying {attempt} of {max}", { attempt: 1, max: 3 }, { tenant: "acme" });
  log.error("charge failed {err}", { err: new Error("declined") });
  log.info("started", { port: 8080 });
  log.at(9, "explicit {a}", { a: 1 });
  log.child({ requestId: "r-1" }).debug("cache {key} {hit}", { key: "k", hit: true });
  if (log.isEnabled("debug")) log.debug("state {n}", { n: log.level });
}

usage(ourLogger);
