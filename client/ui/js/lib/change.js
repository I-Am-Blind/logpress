// A shape's count in two windows of one length, compared. Pure.

/**
 * How far apart two counts must be, in standard deviations of their
 * difference, before the change is named. Were both windows at one rate, a
 * difference this large would come by chance about 6 times in 100,000, so
 * among thousands of shapes few are named by chance.
 */
export const CLEAR = 4;

/**
 * How a shape's count moved from `a`, in the window before, to `b`, in this
 * one of the same length: `new` when it had no line before, `change` with
 * `relative` (b / a − 1) when the difference is too large to be chance, and
 * `steady` when it is not.
 */
export function shapeChange(a, b) {
  const n = a + b;
  if (!(n > 0)) return { kind: "steady" };
  // At one rate, b − a is a difference of two counts with variance a + b; one
  // is taken off it for the counts being whole numbers.
  const z = (Math.abs(b - a) - 1) / Math.sqrt(n);
  if (!(z >= CLEAR)) return { kind: "steady" };
  if (a === 0) return { kind: "new" };
  return { kind: "change", relative: b / a - 1 };
}
