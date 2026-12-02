import {
  FRAME_HEADER_LEN,
  FRAME_HELLO,
  FRAME_KEY_REG,
  FRAME_TEMPLATE_REG,
  PROTOCOL_VERSION,
  writeStr,
  writeUvarint,
} from "./wire.ts";

/** Templates longer than this are truncated at a UTF-8 boundary before registration. */
export const MAX_TEMPLATE_BYTES = 64 * 1024;
/** Placeholder / attribute key names are capped like any other string. */
export const MAX_NAME_BYTES = 256;

/** Stamp the 6 byte frame header and cut the buffer to size. */
function finish(scratch: Buffer, end: number, type: number): Buffer {
  scratch.writeUInt32LE(end - 4, 0);
  scratch[4] = 0; // flags: client -> agent, reserved bits clear
  scratch[5] = type;
  const out = Buffer.allocUnsafe(end);
  scratch.copy(out, 0, 0, end);
  return out;
}

export function helloFrame(
  service: string,
  instanceId: string,
  pid: number,
  startUnixNanos: bigint,
): Buffer {
  const scratch = Buffer.allocUnsafe(FRAME_HEADER_LEN + 32 + 3 * (service.length + instanceId.length) + 32);
  let p = FRAME_HEADER_LEN;
  p = writeUvarint(scratch, p, PROTOCOL_VERSION);
  p = writeStr(scratch, p, service, MAX_NAME_BYTES);
  p = writeStr(scratch, p, instanceId, MAX_NAME_BYTES);
  p = writeUvarint(scratch, p, pid);
  scratch.writeBigUInt64LE(startUnixNanos, p);
  p += 8;
  return finish(scratch, p, FRAME_HELLO);
}

export function templateRegFrame(siteId: number, template: string, names: readonly string[]): Buffer {
  let bound = FRAME_HEADER_LEN + 10 + 3 * template.length + 5 + 10;
  for (const n of names) bound += 3 * n.length + 5;
  const scratch = Buffer.allocUnsafe(Math.min(bound, MAX_TEMPLATE_BYTES + 4096 + names.length * 262));
  let p = FRAME_HEADER_LEN;
  p = writeUvarint(scratch, p, siteId);
  p = writeStr(scratch, p, template, MAX_TEMPLATE_BYTES);
  p = writeUvarint(scratch, p, names.length);
  for (let i = 0; i < names.length; i++) p = writeStr(scratch, p, names[i]!, MAX_NAME_BYTES);
  return finish(scratch, p, FRAME_TEMPLATE_REG);
}

export function keyRegFrame(keyId: number, name: string): Buffer {
  const scratch = Buffer.allocUnsafe(FRAME_HEADER_LEN + 10 + 3 * name.length + 5);
  let p = FRAME_HEADER_LEN;
  p = writeUvarint(scratch, p, keyId);
  p = writeStr(scratch, p, name, MAX_NAME_BYTES);
  return finish(scratch, p, FRAME_KEY_REG);
}

/**
 * Placeholder names in template order.
 *
 * The grammar is specified once, in `crates/codec/src/template.rs`;
 * test/protocol-parity.test.mjs replays that module's own vectors through
 * this function.
 *
 *   - `{name}` is a placeholder, closed by the first `}`, so `{a{b}` is a
 *     placeholder named `a{b`, not a nested one.
 *   - `{{` and `}}` are literal braces and start nothing.
 *   - a lone `}` is text.
 *   - an unterminated `{` ends the scan: the rest of the template is text.
 *
 * Names are trimmed here, since they are the keys the type checker matches
 * against the argument object; the agent never reads a name and is stricter
 * about what it stores. This scan still counts one placeholder per argument
 * position the agent expects, so it stays permissive even where the agent
 * would refuse the template.
 *
 * `maxParams` caps the names collected, not the scan: a template with more
 * placeholders than a record can carry still registers fewer names than the
 * agent counts, and the agent then rejects records from that site on arity.
 */
export function parseTemplate(template: string, maxParams: number): string[] {
  const names: string[] = [];
  const len = template.length;
  for (let i = 0; i < len; i++) {
    const c = template.charCodeAt(i);
    if (c === 0x7b /* { */) {
      if (template.charCodeAt(i + 1) === 0x7b) {
        i++;
        continue;
      }
      const end = template.indexOf("}", i + 1);
      if (end < 0) break;
      if (names.length < maxParams) names.push(template.slice(i + 1, end).trim());
      i = end;
    } else if (c === 0x7d /* } */ && template.charCodeAt(i + 1) === 0x7d) {
      i++;
    }
  }
  return names;
}
