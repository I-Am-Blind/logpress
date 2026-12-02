/**
 * The `{placeholder}` grammar, at compile time and at run time.
 *
 * The types are `@logpress/node`'s, copied here so this package installs on
 * its own. `typecheck/parity.ts` compiles both sets against each other, so
 * a change to one that the other does not follow fails the build.
 *
 * The runtime half is what a distro needs and the native SDK does not:
 * OTLP has no deferred formatting, so the message is rendered here, from
 * the *converted* value, since that is the same value sent on the wire as
 * an attribute. That lets logpress re-render `{OriginalFormat}` and get
 * back the bytes it was sent. See `docs/ANOMALY-ATTRIBUTES.md`.
 *
 * The grammar is `crates/codec/src/template.rs`'s, which is also
 * `parseTemplate` in `@logpress/node`:
 *
 *   - `{name}` is a placeholder, closed by the first `}`, so `{a{b}` is a
 *     placeholder named `a{b`.
 *   - `{{` and `}}` are literal braces and start nothing.
 *   - a lone `}` is text.
 *   - an unterminated `{` ends the scan: the rest of the template is text.
 */

/** Attribute bags: arbitrary keys, values converted per record. */
export type Attrs = Record<string, unknown>;

type Whitespace = " " | "\t" | "\n" | "\r";

type TrimLeft<S extends string> = S extends `${Whitespace}${infer R}` ? TrimLeft<R> : S;
type TrimRight<S extends string> = S extends `${infer R}${Whitespace}` ? TrimRight<R> : S;
type Trim<S extends string> = TrimRight<TrimLeft<S>>;

/**
 * The placeholder names in `S`, as a union. `never` when there are none, and
 * also `never` for a non-literal `string`, so a template built at runtime is
 * simply unchecked.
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
 * Extra keys are allowed because the renderer ignores them; intersecting
 * with `Attrs` avoids excess-property-check errors on object literals.
 */
export type TemplateArgs<S extends string> = { [K in TemplateParams<S>]: unknown } & Attrs;

/**
 * The trailing parameters of a log call. A template with placeholders makes
 * the argument object required, catching a `log.info("user {id}")` call
 * that forgot the values. A template without placeholders leaves both
 * optional.
 */
export type LogArgs<S extends string> = [TemplateParams<S>] extends [never]
  ? [args?: Attrs | null, attrs?: Attrs | null]
  : [args: TemplateArgs<S>, attrs?: Attrs | null];

/**
 * A value in the shape OTLP carries it.
 *
 * Every JS value becomes one of these before it is either rendered or sent, so
 * the message text and the attribute can never disagree about what a value was.
 */
export type WireValue = string | number | boolean | Uint8Array;

/**
 * A template split once: literal text, and the index of the value that fills
 * each hole.
 */
export interface CompiledTemplate {
  /** Placeholder names in template order, trimmed, as the argument keys. */
  readonly names: readonly string[];
  /** Literal strings and value indices, in render order. */
  readonly parts: ReadonlyArray<string | number>;
}

/**
 * Templates are compiled once and kept by string identity, exactly as
 * `@logpress/node` keys its call sites. The cap is there for the same reason:
 * an application that builds its template per call would otherwise grow this
 * map without bound. Over the cap the template is recompiled every time, which
 * is slower and still correct.
 */
const MAX_COMPILED = 65_536;
const compiled = new Map<string, CompiledTemplate>();

export function compileTemplate(template: string): CompiledTemplate {
  const hit = compiled.get(template);
  if (hit !== undefined) return hit;

  const names: string[] = [];
  const parts: Array<string | number> = [];
  let text = "";
  let i = 0;
  const len = template.length;

  while (i < len) {
    const c = template.charCodeAt(i);
    if (c === 0x7b /* { */ && template.charCodeAt(i + 1) === 0x7b) {
      text += "{";
      i += 2;
    } else if (c === 0x7d /* } */ && template.charCodeAt(i + 1) === 0x7d) {
      text += "}";
      i += 2;
    } else if (c === 0x7b) {
      const close = template.indexOf("}", i + 1);
      if (close < 0) {
        // Unterminated: the rest is text, and no value is consumed for it.
        text += template.slice(i);
        break;
      }
      if (text.length > 0) {
        parts.push(text);
        text = "";
      }
      parts.push(names.length);
      names.push(template.slice(i + 1, close).trim());
      i = close + 1;
    } else {
      text += template[i];
      i++;
    }
  }
  if (text.length > 0) parts.push(text);

  const result: CompiledTemplate = { names, parts };
  if (compiled.size < MAX_COMPILED) compiled.set(template, result);
  return result;
}

/** Render a compiled template from values already converted by `toWire`. */
export function renderTemplate(t: CompiledTemplate, values: readonly WireValue[]): string {
  let out = "";
  for (const part of t.parts) {
    out += typeof part === "string" ? part : wireText(values[part] ?? "");
  }
  return out;
}

/**
 * Convert any JS value to the one OTLP shape that survives the round trip.
 *
 * The rules are `@logpress/node`'s, with two adjustments OTLP forces. An
 * integer outside the safe range becomes text, because the OTLP encoder tags
 * every `Number.isInteger` value as a 64-bit int and `1e21` does not fit one.
 * `null` and `undefined` become the empty string, because OTLP has no null and
 * an absent attribute would leave the hole it was meant to fill unmatched.
 *
 * Objects are stringified with `String(v)`, never `JSON.stringify`: a cheap
 * fallback that cannot recurse into a cycle or serialise a megabyte by
 * accident.
 */
export function toWire(v: unknown): WireValue {
  switch (typeof v) {
    case "string":
      return v;
    case "boolean":
      return v;
    case "number":
      // Non-finite and unsafe integers go as text: neither survives the
      // int/double tagging the OTLP encoder applies by `Number.isInteger`.
      if (!Number.isFinite(v)) return String(v);
      if (Number.isInteger(v) && !Number.isSafeInteger(v)) return String(v);
      return v;
    case "bigint":
      return v >= -9007199254740991n && v <= 9007199254740991n ? Number(v) : v.toString();
    case "undefined":
      return "";
    default:
      if (v === null) return "";
      if (v instanceof Uint8Array) return v;
      return String(v);
  }
}

/**
 * The text logpress will render for a wire value.
 *
 * This mirrors `attr_text` in `crates/agent/src/otlp/mod.rs`, which the
 * agent uses to re-render `{OriginalFormat}` before accepting a record onto
 * the template fast path. Doubles are the one place the two can disagree,
 * since Rust and JavaScript pick different exponent thresholds for the same
 * `f64`; disagreeing costs a missed optimisation, not a wrong message.
 */
export function wireText(v: WireValue): string {
  if (typeof v === "string") return v;
  if (v instanceof Uint8Array) {
    let hex = "";
    for (const b of v) hex += b.toString(16).padStart(2, "0");
    return hex;
  }
  return String(v);
}
