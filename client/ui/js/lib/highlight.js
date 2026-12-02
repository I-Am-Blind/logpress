// Where a search needle falls in a line. Pure.
//
// The engine's `--contains` is a case-sensitive substring of the body, so the
// highlight is too: what is marked is exactly what matched.

/**
 * Splits `text` into runs: `[{ text, hit }]`, where `hit` runs are the
 * non-overlapping occurrences of `needle`, left to right.
 */
export function segments(text, needle) {
  const s = String(text ?? "");
  if (!needle) return s ? [{ text: s, hit: false }] : [];
  const out = [];
  let from = 0;
  for (;;) {
    const at = s.indexOf(needle, from);
    if (at < 0) break;
    if (at > from) out.push({ text: s.slice(from, at), hit: false });
    out.push({ text: needle, hit: true });
    from = at + needle.length;
  }
  if (from < s.length) out.push({ text: s.slice(from), hit: false });
  return out;
}

/** The first line of a body, and how many more lines it has. */
export function firstLine(body) {
  const s = String(body ?? "");
  const nl = s.indexOf("\n");
  if (nl < 0) return { line: s, more: 0 };
  let more = 0;
  for (let i = nl; i < s.length; i++) if (s.charCodeAt(i) === 10) more++;
  // A trailing newline is not a line.
  if (s.endsWith("\n")) more--;
  return { line: s.slice(0, nl).replace(/\r$/, ""), more };
}
