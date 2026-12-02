// The volume chart: lines over time, stacked by severity, with drag to zoom.
//
// Errors sit on the baseline, warnings above them and everything else on
// top, so errors share a baseline and can be compared across time.

import { h, s, clear, fill } from "../dom.js";
import { linear, timeTicks, bin, stack } from "../lib/scale.js";
import { alignDown, widthWords, clock, day, sameDay, MINUTE } from "../lib/time.js";
import { int } from "../lib/format.js";

const AXIS = 20;

export class VolumeChart {
  constructor(root, { onZoom, onZoomOut }) {
    this.root = root;
    this.onZoom = onZoom;
    this.onZoomOut = onZoomOut;
    this.view = { from: 0, to: 1, barMs: MINUTE, layers: null, utc: false, zoomed: false };
    this.bars = [];
    this.drag = null;

    this.peak = h("span", { class: "chart-peak" });
    this.zoomOut = h("button", { class: "link-button", type: "button", hidden: true, onclick: () => this.onZoomOut?.() }, "Zoom out");
    this.legend = h("span", { class: "chart-legend", "aria-hidden": "true" },
      h("span", { class: "legend-item" }, h("span", { class: "legend-swatch error" }), "Errors"),
      h("span", { class: "legend-item" }, h("span", { class: "legend-swatch warn" }), "Warnings"),
      h("span", { class: "legend-item" }, h("span", { class: "legend-swatch rest" }), "Other"),
    );
    this.svg = s("svg", { class: "chart-svg", role: "img", "aria-label": "Lines over time. Drag across it to zoom in." });
    this.tip = h("div", { class: "chart-tip", hidden: true });
    root.append(h("div", { class: "chart-head" }, this.peak, this.zoomOut, this.legend), this.svg, this.tip);

    this.svg.addEventListener("pointerdown", (e) => this.down(e));
    this.svg.addEventListener("pointermove", (e) => this.moveTo(e));
    this.svg.addEventListener("pointerup", (e) => this.up(e));
    this.svg.addEventListener("pointercancel", () => this.cancel());
    this.svg.addEventListener("pointerleave", () => this.hideHover());
    this.svg.addEventListener("dblclick", () => this.onZoomOut?.());
    new ResizeObserver(() => this.render()).observe(this.svg);
  }

  /** Updates what is drawn; any field left out keeps its value. */
  set(patch) {
    this.view = { ...this.view, ...patch };
    this.render();
  }

  size() {
    return { w: Math.max(1, this.svg.clientWidth), hgt: Math.max(AXIS + 8, this.svg.clientHeight) };
  }

  render() {
    const { from, to, barMs, layers, utc, zoomed } = this.view;
    const { w, hgt } = this.size();
    const plot = hgt - AXIS;
    this.x = linear([from, to], [0, w]);
    this.svg.setAttribute("viewBox", `0 0 ${w} ${hgt}`);
    clear(this.svg);
    this.zoomOut.hidden = !zoomed;

    const start = alignDown(from, barMs);
    this.bars = layers ? bin(layers, start, to, barMs).map((b) => ({ t: b.t, ...stack(b.layers.all, b.layers.warnUp, b.layers.errorUp) })) : [];
    const max = this.bars.reduce((m, b) => Math.max(m, b.total), 0);
    const layered = Boolean(layers && (layers.warnUp || layers.errorUp));
    this.legend.hidden = !layered || this.view.failed;
    this.peak.textContent = this.view.failed
      ? ""
      : layers
        ? max > 0
          ? `${int(max)} ${max === 1 ? "line" : "lines"} in the busiest ${widthWords(barMs)}`
          : "No lines in this window"
        : "Counting";

    const g = s("g");
    if (max > 0) {
      const y = (n) => (n > 0 ? Math.max(1, Math.round((plot * n) / max)) : 0);
      for (const b of this.bars) {
        const x0 = Math.max(0, this.x(b.t));
        const x1 = Math.min(w, this.x(b.t + barMs));
        let bw = x1 - x0;
        if (bw <= 0) continue;
        if (bw >= 3) bw -= 1;
        let top = plot;
        for (const [part, cls] of [["error", "bar-error"], ["warn", "bar-warn"], ["rest", "bar-rest"]]) {
          const ht = y(b[part]);
          if (!ht) continue;
          if (top < plot) top -= 1;
          top -= ht;
          g.append(s("rect", { class: cls, x: x0.toFixed(2), y: top, width: bw.toFixed(2), height: ht }));
        }
      }
    }
    this.svg.append(g);

    this.svg.append(s("line", { class: "axis-line", x1: 0, x2: w, y1: plot + 0.5, y2: plot + 0.5 }));
    const ticks = timeTicks(from, to, Math.max(2, Math.floor(w / 110)), { utc });
    for (const t of ticks) {
      const tx = Math.round(this.x(t.t)) + 0.5;
      if (tx < 0 || tx > w) continue;
      this.svg.append(s("line", { class: "axis-tick", x1: tx, x2: tx, y1: plot, y2: plot + 4 }));
      const anchor = tx < 28 ? "start" : tx > w - 28 ? "end" : "middle";
      this.svg.append(s("text", { class: "axis-label", x: tx, y: plot + 16, "text-anchor": anchor }, t.label));
    }

    this.hoverLine = s("line", { class: "hover-line", x1: 0, x2: 0, y1: 0, y2: plot, visibility: "hidden" });
    this.brush = s("rect", { class: "brush", x: 0, y: 0, width: 0, height: plot, visibility: "hidden" });
    this.svg.append(this.hoverLine, this.brush);
    this.plot = plot;
    this.width = w;
  }

  local(e) {
    const r = this.svg.getBoundingClientRect();
    return Math.max(0, Math.min(this.width, e.clientX - r.left));
  }

  barAt(px) {
    const { barMs, from } = this.view;
    const t = this.x.invert(px);
    const start = alignDown(from, barMs);
    const i = Math.floor((t - start) / barMs);
    return this.bars[i] ? { bar: this.bars[i], i } : null;
  }

  down(e) {
    if (e.button !== 0 || !this.view.layers) return;
    this.svg.setPointerCapture(e.pointerId);
    this.drag = { x0: this.local(e), x1: this.local(e) };
    this.hideHover();
  }

  moveTo(e) {
    const px = this.local(e);
    if (this.drag) {
      this.drag.x1 = px;
      const a = Math.min(this.drag.x0, px);
      const b = Math.max(this.drag.x0, px);
      this.brush.setAttribute("x", a);
      this.brush.setAttribute("width", Math.max(0, b - a));
      this.brush.setAttribute("visibility", b - a >= 2 ? "visible" : "hidden");
      return;
    }
    this.showHover(px);
  }

  up(e) {
    if (!this.drag) return;
    const { x0 } = this.drag;
    const x1 = this.local(e);
    this.drag = null;
    this.brush.setAttribute("visibility", "hidden");
    if (Math.abs(x1 - x0) < 4) return;
    const { barMs, from, to } = this.view;
    let t0 = alignDown(this.x.invert(Math.min(x0, x1)), barMs);
    let t1 = alignDown(this.x.invert(Math.max(x0, x1)), barMs) + barMs;
    t0 = Math.max(t0, alignDown(from, barMs));
    t1 = Math.min(t1, to);
    if (t1 - t0 < MINUTE) {
      const mid = (t0 + t1) / 2;
      t0 = Math.round(mid - MINUTE / 2);
      t1 = t0 + MINUTE;
    }
    this.onZoom?.(t0, t1);
  }

  cancel() {
    this.drag = null;
    this.brush?.setAttribute("visibility", "hidden");
  }

  showHover(px) {
    const hit = this.barAt(px);
    if (!hit || !this.view.layers) return this.hideHover();
    const { bar } = hit;
    const { barMs, utc } = this.view;
    const cx = Math.round(this.x(bar.t + barMs / 2)) + 0.5;
    this.hoverLine.setAttribute("x1", cx);
    this.hoverLine.setAttribute("x2", cx);
    this.hoverLine.setAttribute("visibility", "visible");
    const end = bar.t + barMs;
    const when = sameDay(bar.t, end - 1, { utc })
      ? `${day(bar.t, { utc })}, ${clock(bar.t, { utc, millis: false }).slice(0, barMs < MINUTE ? 8 : 5)}–${clock(end, { utc, millis: false }).slice(0, barMs < MINUTE ? 8 : 5)}`
      : `${day(bar.t, { utc })} – ${day(end - 1, { utc })}`;
    const rows = [h("div", { class: "chart-tip-time" }, when)];
    const layered = this.view.layers.warnUp || this.view.layers.errorUp;
    if (layered) {
      rows.push(
        h("div", { class: "chart-tip-row" }, h("span", {}, "Errors"), h("span", {}, int(bar.error))),
        h("div", { class: "chart-tip-row" }, h("span", {}, "Warnings"), h("span", {}, int(bar.warn))),
        h("div", { class: "chart-tip-row" }, h("span", {}, "Other"), h("span", {}, int(bar.rest))),
      );
    }
    rows.push(h("div", { class: "chart-tip-row" }, h("span", {}, "All lines"), h("span", {}, int(bar.total))));
    fill(this.tip, rows);
    this.tip.hidden = false;
    // Keep the tip inside the chart, on whichever side of the cursor has room.
    const pad = parseFloat(getComputedStyle(this.root).paddingLeft) || 0;
    const tipW = this.tip.offsetWidth;
    const left = cx + 12 + tipW > this.width ? cx - 12 - tipW : cx + 12;
    this.tip.style.left = `${pad + Math.max(0, left)}px`;
  }

  hideHover() {
    this.hoverLine?.setAttribute("visibility", "hidden");
    this.tip.hidden = true;
  }
}
