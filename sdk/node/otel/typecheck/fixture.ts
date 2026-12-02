/**
 * Every line here either must compile or is marked `@ts-expect-error`.
 *
 * An unused `@ts-expect-error` is itself an error, so a change that makes the
 * checking too loose fails as loudly as one that makes it too strict. This is
 * the same fixture shape `sdk/node/typecheck/fixture.ts` uses, against the same
 * grammar, because the two packages promise the same compile-time check.
 */
import { init, type Attrs, type LogArgs, type TemplateArgs, type TemplateParams } from "../dist/esm/index.js";

const { log } = init({ service: "checkout" });

const userId = 1;
const amountCents = 2;

// Placeholder names

log.info("user {userId} paid {amountCents}", { userId, amountCents });
log.info("user {userId} paid {amountCents}", { userId, amountCents, extra: true });
log.info("user { userId } paid {amountCents}", { userId, amountCents });
log.info("no placeholders at all");
log.info("no placeholders at all", { anything: 1 });
log.info("set {{a,b}} has {n} members", { n: 3 });
log.info("unterminated {userId", {});
log.debug("a } is text", {});

// @ts-expect-error amountCents is missing
log.info("user {userId} paid {amountCents}", { userId });
// @ts-expect-error the argument object is missing entirely
log.info("user {userId} paid {amountCents}");
// @ts-expect-error userid is not userId
log.info("user {userId}", { userid: 1 });

// A template built at run time degrades to unchecked, not to an error.
const built: string = `user {userId}`;
log.info(built, { whatever: 1 });

// Every level

log.trace("t {a}", { a: 1 });
log.debug("d {a}", { a: 1 });
log.warn("w {a}", { a: 1 });
log.error("e {a}", { a: 1 });
log.fatal("f {a}", { a: 1 });
log.at(9, "explicit {a}", { a: 1 });
// @ts-expect-error at() checks its template too
log.at(9, "explicit {a}", {});

// Children and attributes

const child = log.child({ requestId: "r-1" });
child.info("handled {path}", { path: "/pay" }, { tenant: "acme" });
const _enabled: boolean = child.isEnabled("debug");
const _level: number = child.level;

// @ts-expect-error child fields are attributes, not a template
log.child("requestId");

// Declared-anomaly helpers

log.expect_("balance.non_negative", amountCents >= 0);
log.expect_("balance.non_negative", amountCents >= 0, { amountCents });
log.checkpoint("cart.validated");
log.checkpoint("cart.validated", { items: 3 });
log.baseline("cart.items", 3);
log.baseline("cart.items", 3, { tenant: "acme" });

// @ts-expect-error an invariant needs an outcome
log.expect_("balance.non_negative");
// @ts-expect-error a baseline's value is a number
log.baseline("cart.items", "three");

// The helper types

type Assert<T, Expected> = [T] extends [Expected] ? ([Expected] extends [T] ? true : never) : never;
const assertType = <T, Expected>(_ok: Assert<T, Expected> = true as Assert<T, Expected>): void => {};

assertType<TemplateParams<"user {userId} paid {amountCents}">, "userId" | "amountCents">();
assertType<TemplateParams<"no placeholders">, never>();
assertType<TemplateParams<"set {{a,b}} has {n}">, "n">();
assertType<TemplateParams<"{ spaced }">, "spaced">();
assertType<TemplateParams<string>, never>();
assertType<TemplateArgs<"a {x}">, { x: unknown } & Attrs>();
assertType<LogArgs<"no holes">, [args?: Attrs | null, attrs?: Attrs | null]>();
