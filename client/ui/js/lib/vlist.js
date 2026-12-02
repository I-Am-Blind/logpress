// The arithmetic of a virtual list: which rows to draw for a scroll position,
// and where to scroll so a row is visible. Pure; the list component in
// `components/list.js` applies it to the DOM.

/**
 * The rows to draw: `[start, end)` and the pixel offset of `start`.
 * `overscan` extra rows are drawn above and below so fast scrolling does not
 * show blank space before the next frame.
 */
export function visibleWindow({ scrollTop, viewport, rowHeight, count, overscan = 8 }) {
  if (count <= 0 || rowHeight <= 0) return { start: 0, end: 0, offset: 0 };
  const top = Math.max(0, scrollTop);
  const first = Math.floor(top / rowHeight);
  const shown = Math.ceil(Math.max(0, viewport) / rowHeight) + 1;
  const start = Math.max(0, Math.min(count - 1, first - overscan));
  const end = Math.min(count, first + shown + overscan);
  return { start, end, offset: start * rowHeight };
}

/** The total scroll height of `count` rows. */
export function totalHeight(count, rowHeight) {
  return Math.max(0, count) * rowHeight;
}

/**
 * The scroll position that brings row `index` fully into view with the least
 * movement, or null when it is already in view.
 */
export function revealScroll({ index, scrollTop, viewport, rowHeight }) {
  const top = index * rowHeight;
  const bottom = top + rowHeight;
  if (top < scrollTop) return top;
  if (bottom > scrollTop + viewport) return Math.max(0, bottom - viewport);
  return null;
}

/** `index` moved by `delta`, kept inside `[0, count)`. -1 when there are no rows. */
export function step(index, delta, count) {
  if (count <= 0) return -1;
  if (index < 0) return delta >= 0 ? 0 : count - 1;
  return Math.max(0, Math.min(count - 1, index + delta));
}

/** The row under a point `y` pixels from the top of the scrolled content. */
export function rowAt(y, rowHeight, count) {
  if (count <= 0) return -1;
  const i = Math.floor(y / rowHeight);
  return i >= 0 && i < count ? i : -1;
}
