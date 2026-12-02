/**
 * Compile-time placeholder extraction.
 *
 * A call site is a string literal, so these types read the placeholder names
 * out of it: `log.info("user {userId}", { userId })` fails to compile when a
 * key is missing or misspelled.
 *
 * The grammar mirrors `parseTemplate` in frames.ts and is pinned to it by
 * test/types.test.mjs:
 *
 *   - `{name}` is a placeholder, and `name` is trimmed.
 *   - `{{` is a literal `{` and starts no placeholder.
 *   - an unterminated `{` ends the scan; the rest of the template is text.
 */

/** Attribute bags: keys registered once, values encoded per record. */
export type Attrs = Record<string, unknown>;

type Whitespace = " " | "\t" | "\n" | "\r";

type TrimLeft<S extends string> = S extends `${Whitespace}${infer R}` ? TrimLeft<R> : S;
type TrimRight<S extends string> = S extends `${infer R}${Whitespace}` ? TrimRight<R> : S;
type Trim<S extends string> = TrimRight<TrimLeft<S>>;

/**
 * The placeholder names in `S`, as a union. `never` when there are none, and
 * also `never` for a non-literal `string`, so a template built at runtime is
 * simply unchecked.
 *
 * Written tail-recursively (the accumulator is a parameter, not a union built
 * on the way out) so a template with dozens of placeholders does not hit
 * TypeScript's instantiation-depth limit.
 */
export type TemplateParams<S extends string, Acc = never> = string extends S
  ? never
  : S extends `${string}{${infer Rest}`
    ? Rest extends `{${infer AfterEscape}`
      ? TemplateParams<AfterEscape, Acc> // `{{` is a literal brace
      : Rest extends `${infer Name}}${infer Tail}`
        ? TemplateParams<Tail, Acc | Trim<Name>>
        : Acc // unterminated `{`: the rest is literal text
    : Acc;

/**
 * The argument object a template demands: every placeholder is required.
 * Extra keys are allowed because the encoder ignores them; intersecting with
 * `Attrs` avoids excess-property-check errors on object literals.
 */
export type TemplateArgs<S extends string> = { [K in TemplateParams<S>]: unknown } & Attrs;

/**
 * The trailing parameters of a log call. A template with placeholders makes
 * the argument object required, catching a `log.info("user {id}")` call that
 * forgot the values. A template without placeholders leaves both optional.
 */
export type LogArgs<S extends string> = [TemplateParams<S>] extends [never]
  ? [args?: Attrs | null, attrs?: Attrs | null]
  : [args: TemplateArgs<S>, attrs?: Attrs | null];
