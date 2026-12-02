// The rows of a trace waterfall, from `logpress waterfall --json`. Pure.
//
// The engine builds the tree from stored parent numbers, never from times, so
// this module only lays it out: one row per span, in tree order, and the
// span's lines beneath it when it is open.

/** Where a span's bar starts and ends, in nanoseconds from the trace's start. */
export function extent(node) {
  const start = node.offset_ns ?? 0;
  if (Number.isFinite(node.duration_ns)) return { start, end: start + node.duration_ns, open: false };
  // A span that never finished has no end; its last line is a lower bound.
  let end = start;
  for (const l of node.lines ?? []) end = Math.max(end, l.offset_ns ?? start);
  return { start, end, open: true };
}

function key(node, path) {
  return node.span_id ?? (Number.isFinite(node.index) ? `#${node.index}` : path);
}

/**
 * The rows to draw, top to bottom. A span is `{ type: "span", key, depth,
 * node, start, end, open, lines }`; when `isOpen(key)` is true its lines follow
 * as `{ type: "line", depth, line }`. Lines with no span come last.
 */
export function rows(report, isOpen = () => true) {
  const out = [];
  const walk = (node, depth, path) => {
    const k = key(node, path);
    const e = extent(node);
    out.push({ type: "span", key: k, depth, node, ...e, lines: (node.lines ?? []).length });
    if (isOpen(k)) for (const line of node.lines ?? []) out.push({ type: "line", depth: depth + 1, line });
    (node.children ?? []).forEach((c, i) => walk(c, depth + 1, `${path}.${i}`));
  };
  (report?.roots ?? []).forEach((r, i) => walk(r, 0, String(i)));
  const loose = report?.loose_lines ?? [];
  if (loose.length) {
    out.push({ type: "loose", key: "loose", depth: 0, lines: loose.length });
    if (isOpen("loose")) for (const line of loose) out.push({ type: "line", depth: 1, line });
  }
  return out;
}

/** The trace's length in nanoseconds: its window, or the furthest bar or line. */
export function span(report) {
  let end = report?.window?.duration_ns ?? 0;
  for (const r of rows(report)) {
    if (r.type === "span") end = Math.max(end, r.end);
    if (r.type === "line") end = Math.max(end, r.line.offset_ns ?? 0);
  }
  return Math.max(end, 1);
}

/** Every line in the trace, whatever span holds it. */
export function lineCount(report) {
  let n = (report?.loose_lines ?? []).length;
  const walk = (node) => {
    n += (node.lines ?? []).length;
    (node.children ?? []).forEach(walk);
  };
  (report?.roots ?? []).forEach(walk);
  return n;
}

/** Round tick steps across `[0, total]` nanoseconds: 1, 2 or 5 times a power of ten. */
export function durationTicks(total, max) {
  if (!(total > 0) || max < 1) return [0];
  const raw = total / max;
  const p = 10 ** Math.floor(Math.log10(raw));
  const stepNs = [1, 2, 5, 10].map((m) => m * p).find((s) => s >= raw) ?? 10 * p;
  const out = [];
  for (let t = 0; t <= total + 1e-9 && out.length <= max + 1; t += stepNs) out.push(t);
  return out;
}
