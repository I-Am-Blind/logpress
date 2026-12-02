// A virtual list: as many rows as you like, as many elements as fit on screen.
//
// Row elements are pooled and each keeps the index `i % poolSize`, so
// scrolling by one row re-renders one element, not all of them.

import { visibleWindow, totalHeight, revealScroll, step } from "../lib/vlist.js";
import { h } from "../dom.js";

let lists = 0;

export class VirtualList {
  /**
   * `render(el, item, index)` fills a row element. `onActivate(index)` runs on
   * click and Enter; `onSelect(index)` whenever the selection moves.
   */
  constructor(root, { rowHeight, render, onActivate, onSelect, label }) {
    this.root = root;
    this.rowHeight = rowHeight;
    this.render = render;
    this.onActivate = onActivate;
    this.onSelect = onSelect;
    this.items = [];
    this.selected = -1;
    this.pool = [];
    this.frame = 0;
    this.prefix = `list${++lists}`;

    root.classList.add("list");
    root.tabIndex = 0;
    root.setAttribute("role", "listbox");
    if (label) root.setAttribute("aria-label", label);
    this.sizer = h("div", { class: "list-sizer" });
    this.rows = h("div", { class: "list-rows" });
    root.append(this.sizer, this.rows);

    root.addEventListener("scroll", () => this.schedule(), { passive: true });
    new ResizeObserver(() => this.schedule()).observe(root);
    this.rows.addEventListener("click", (e) => {
      const el = e.target.closest("[data-i]");
      if (!el || el.dataset.i === "") return;
      const i = Number(el.dataset.i);
      this.select(i, { reveal: false });
      this.onActivate?.(i, this.items[i]);
    });
  }

  /** Replaces the items. The scroll position returns to the top unless kept. */
  setItems(items, { keepScroll = false, keepSelection = false } = {}) {
    this.items = items;
    if (!keepSelection || this.selected >= items.length) this.selected = -1;
    this.sizer.style.height = `${totalHeight(items.length, this.rowHeight)}px`;
    if (!keepScroll) this.root.scrollTop = 0;
    this.invalidate();
  }

  /** Redraws every visible row, for when how rows look has changed. */
  invalidate() {
    for (const el of this.pool) el.dataset.i = "";
    this.draw();
  }

  schedule() {
    if (this.frame) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = 0;
      this.draw();
    });
  }

  draw() {
    const { start, end } = visibleWindow({
      scrollTop: this.root.scrollTop,
      viewport: this.root.clientHeight,
      rowHeight: this.rowHeight,
      count: this.items.length,
      overscan: 8,
    });
    const need = end - start;
    if (this.pool.length < need) {
      while (this.pool.length < need) {
        const el = h("div", { role: "option", "data-i": "" });
        this.rows.append(el);
        this.pool.push(el);
      }
      // A larger pool changes which element holds which index.
      for (const el of this.pool) el.dataset.i = "";
    }
    const size = this.pool.length;
    const used = new Set();
    for (let i = start; i < end; i++) {
      const el = this.pool[i % size];
      used.add(el);
      if (el.dataset.i !== String(i)) {
        el.dataset.i = String(i);
        el.id = `${this.prefix}-${i}`;
        el.style.transform = `translateY(${i * this.rowHeight}px)`;
        this.render(el, this.items[i], i);
        el.setAttribute("role", "option");
      }
      el.hidden = false;
      el.setAttribute("aria-selected", i === this.selected ? "true" : "false");
    }
    for (const el of this.pool) {
      if (!used.has(el)) {
        el.hidden = true;
        el.dataset.i = "";
      }
    }
    if (this.selected >= start && this.selected < end) {
      this.root.setAttribute("aria-activedescendant", `${this.prefix}-${this.selected}`);
    } else {
      this.root.removeAttribute("aria-activedescendant");
    }
  }

  /** Selects row `i`, scrolling it into view unless told not to. */
  select(i, { reveal = true } = {}) {
    if (i < 0 || i >= this.items.length) return;
    this.selected = i;
    if (reveal) {
      const top = revealScroll({
        index: i,
        scrollTop: this.root.scrollTop,
        viewport: this.root.clientHeight,
        rowHeight: this.rowHeight,
      });
      if (top !== null) this.root.scrollTop = top;
    }
    this.draw();
    this.onSelect?.(i, this.items[i]);
  }

  /** Moves the selection by `delta` rows. */
  move(delta) {
    const next = step(this.selected, delta, this.items.length);
    if (next >= 0) this.select(next);
  }

  /** Activates the selected row, as a click would. */
  activate() {
    if (this.selected >= 0) this.onActivate?.(this.selected, this.items[this.selected]);
  }
}
