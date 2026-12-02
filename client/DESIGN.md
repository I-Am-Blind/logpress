# The logpress design system

This file is the source of truth for how the desktop client looks and behaves.
The CSS in `ui/css/tokens.css` implements the tokens below under the same
names. When the two disagree, fix the code or change this file on purpose; do
not let them drift.

## Direction: Letterpress

Ink pressed into paper. A log store keeps each line's shape once and prints
every line from it, which is how a press works: the type is set once, and each
impression adds only what changes. The interface borrows that craft and nothing
else. It is typographic, quiet and exact.

- **Paper and ink.** The light theme is warm uncoated stock; the dark theme is
  the ink itself. Both follow the operating system, and a toggle overrides it.
- **Rules, not boxes.** Regions are separated by hairline rules. There are no
  cards, no shadows and no tonal elevation. Nothing sits inside a box inside a
  box.
- **Type does the work.** Hierarchy comes from size, weight and colour of ink,
  never from decoration. Numbers are set in tabular figures wherever they line
  up in a column.
- **Ledger green** is the one brand colour. It marks what the person is acting
  on: focus, selection, the active brush, the variable slots of a shape. It is
  the green of ruled account books: a log is a ledger of events. It never
  means a severity.
- **The memorable thing** is the shape: a log template set in type with its
  variable parts shown as blank quads (see *Shape*, below). Everything around it
  stays plain.

What this direction rules out: serif display headings, a terracotta or
vermilion accent, gradients, glows, drop shadows, bouncy or springy easing,
pure black, pure grey, Inter or system UI faces, tracked capitals as eyebrows
above headings, meta strings joined with middle dots, and arrows appended to
button labels.

## Type

| role | face | file | features |
|---|---|---|---|
| interface | Schibsted Grotesk, variable 400–900 | `ui/fonts/schibsted-grotesk/SchibstedGrotesk-Variable.woff2` | `tnum` in columns, `case` in capitals, `zero` in ids |
| log lines, ids, shapes | Monaspace Xenon 400 and 600 | `ui/fonts/monaspace-xenon/MonaspaceXenon-{Regular,SemiBold}.woff2` | `calt` on (texture healing) |

Both are under the SIL Open Font License 1.1; each `OFL.txt` sits beside its
fonts. Schibsted Grotesk is a subset of the upstream file, made with
`pyftsubset` keeping every layout feature; it has no Reserved Font Name.
Monaspace reserves its name, so its files are the upstream web fonts,
unmodified. Fonts are bundled; the app makes no network request.

The fallbacks exist only for glyphs outside the bundled sets:
`--font-ui: "Schibsted Grotesk", ui-sans-serif, sans-serif` and
`--font-mono: "Monaspace Xenon", ui-monospace, monospace`.

### Scale

| token | size / line height | weight | use |
|---|---|---|---|
| `--fs-label` | 11px / 16px | 560 | small-caps labels (recipe below) |
| `--fs-small` | 12px / 16px | 400 | status line, axis ticks, hints |
| `--fs-body` | 13px / 20px | 400, 500 for controls | everything else in the interface |
| `--fs-mono` | 12.5px / 22px (one row) | 400 | log rows and shapes in lists |
| `--fs-mono-read` | 13px / 20px | 400 | a log body being read in full |
| `--fs-lede` | 17px / 24px | 500 | the one sentence that opens a view |
| `--fs-figure` | 28px / 32px | 650 | a store fact on Overview |

Weights in use: 400, 500, 560, 600, 650, 700. Headings inside a view are 13px
600 in `--ink`; there are no larger headings. The wordmark is 15px 700 with
-0.01em tracking.

### Small-caps labels

The brief asks for small-caps labels and neither face has true small caps, so
one recipe stands in for them and is used nowhere else:
`font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em;
font-weight: 560; font-feature-settings: "case"; color: var(--ink-3)`.

Use it for a field name beside its value, and for column heads. Never above a
heading, never on a button, never as decoration.

### Figures

Counts that line up in a column use `font-variant-numeric: tabular-nums`. A
number in running text or a single large figure uses the default proportional
figures, because tabular commas open up at large sizes. Thousands are grouped
with the reader's locale.

## Colour

Every value below is a CSS custom property on `:root`. Light is the default;
dark applies under `prefers-color-scheme: dark` unless `data-theme="light"` is
set, and always under `data-theme="dark"`.

### Surfaces and ink

| token | light (paper) | dark (ink) | use |
|---|---|---|---|
| `--paper` | `#F0EDE6` | `#14171D` | the page |
| `--sheet` | `#F8F6F1` | `#1A1E26` | fields, popovers, the log body in the detail panel |
| `--wash` | `#E6E2D7` | `#232832` | hover on rows and quiet buttons |
| `--select` | `#DCE6DE` | `#1D3128` | the selected row, the active brush |
| `--rule` | `#D5D0C3` | `#2B313C` | hairlines between regions and rows |
| `--rule-strong` | `#A39D8F` | `#4E5665` | outlines of fields and controls, chart baseline |
| `--ink` | `#1F232B` | `#E9E4D8` | primary text |
| `--ink-2` | `#4A4E56` | `#BEB8AB` | secondary text |
| `--ink-3` | `#5F5D56` | `#A09B8F` | timestamps, labels, hints |
| `--accent` | `#2A6950` | `#86C6A3` | ledger green: focus, selection, links, slots |
| `--on-accent` | `#F8F6F1` | `#14171D` | text on an accent fill |
| `--quad` | `#DCE6DE` | `#1D3128` | the fill of a shape's slot |
| `--quad-rule` | `#9DB9A8` | `#3F6A55` | the outline of a shape's slot |

Contrast, measured with the WCAG formula: every text token is at least 4.5:1
on `--paper`, `--sheet`, `--wash` and `--select` in both themes. The lowest
pair is `--warn` text on `--select` in light, at 4.88:1.

### Severity

| token | light | dark | |
|---|---|---|---|
| `--sev-fatal` | `#8E1F33` | `#FF9CAA` | text and marks, 21 and up |
| `--sev-error` | `#AE2F1D` | `#FF8D78` | 17–20 |
| `--sev-warn` | `#835800` | `#E3B556` | 13–16 |
| `--sev-info` | `#3D5E7A` | `#9EB9D4` | 9–12 |
| `--sev-debug` | `var(--ink-3)` | `var(--ink-3)` | 5–8 |
| `--sev-trace` | `var(--ink-3)` | `var(--ink-3)` | 1–4 |

Chart fills are separate so that bars clear 3:1 against the page:

| token | light | dark |
|---|---|---|
| `--bar-rest` | `#8A857A` | `#6E6A62` |
| `--bar-warn` | `#A67718` | `#C99A3E` |
| `--bar-error` | `#B83A26` | `#E8705B` |

Severity colour never carries meaning alone: every severity also appears as
its word (`ERROR`, `WARN`, …), set in capitals as logs write it.

## Space

A 4px grid. Use the tokens; do not invent in-between values.

| token | value |
|---|---|
| `--sp-1` | 4px |
| `--sp-2` | 8px |
| `--sp-3` | 12px |
| `--sp-4` | 16px |
| `--sp-5` | 24px |
| `--sp-6` | 32px |
| `--sp-7` | 48px |
| `--sp-8` | 64px |

`--gutter` is the left and right margin of every region: 24px, and 16px when
the window is narrower than 900px. Everything in a view starts on the gutter,
so the wordmark, the search field, the chart and the first column of the list
share one left edge.

## Radii

Two values, and nothing is rounded beyond them.

| token | value | use |
|---|---|---|
| `--r-1` | 2px | slots in a shape, match highlights, swatches |
| `--r-2` | 4px | fields, buttons, chips, popovers |

Regions (masthead, query bar, chart, list, panels) have no radius: they are
parts of the page, not objects on it.

## Borders and depth

Borders are the only depth. One-pixel `--rule` lines separate regions and
rows; `--rule-strong` outlines anything you can type into or press. A popover
is `--sheet` with a 1px `--rule-strong` outline and no shadow. The active view
tab carries a 2px `--ink` rule under its label. Nothing casts a shadow, nothing
is blurred, and no surface is lighter or darker to look raised.

Focus is a 2px `--accent` outline at 2px offset on every focusable element,
shown for keyboard focus (`:focus-visible`).

## Motion

| token | value | use |
|---|---|---|
| `--dur-1` | 90ms | colour changes on hover and press |
| `--dur-2` | 160ms | panels and popovers opening |
| `--dur-3` | 240ms | the chart redrawing |
| `--ease` | `cubic-bezier(0.2, 0, 0, 1)` | everything that moves |

Motion answers an action; nothing moves on its own except the progress rule
while the engine runs. Under `prefers-reduced-motion: reduce` every duration is
0 and the progress rule is not drawn; the status line already names the work in
words ("Searching", "Counting shapes").

## Layout

```
┌──────────────────────────────────────────────────────────────────────┐
│ logpress   Logs  Patterns  Overview  Trace          store ⌄    ◐     │ masthead 44px
├──────────────────────────────────────────────────────────────────────┤
│ Search lines …                          15m 1h 24h 7d All  Custom    │ query bar
│ DEBUG INFO WARN ERROR   Service any   Host any   Trace id …          │
├──────────────────────────────────────────────────────────────────────┤
│ ▁▂▃▅▇█▇▅▃▂▁▁▂▃▅▆▇▆▅▃                                                 │ chart 72px + 20px axis
├────────────────────────────────────────────┬─────────────────────────┤
│ 23:58:38.754  ERROR  settled token for …   │ detail panel, 420px     │ list
├────────────────────────────────────────────┴─────────────────────────┤
│ 104,676 lines matched   newest 1,000 listed   Local time  logpress 0.1.0 │ status 28px
└──────────────────────────────────────────────────────────────────────┘
```

- The window is at least 720 × 480. Below 960px wide the detail panel covers
  the list instead of sitting beside it. Below 900px the gutter is 16px. Below
  600px tall the chart's plot shrinks to 44px.
- The query bar shows what applies: everything on Logs and Patterns, only the
  time on Overview, nothing on Trace. A hidden query bar leaves its grid row
  empty; the view and the status line never move up into it.
- Text is left-aligned. Numbers in columns are right-aligned.
- A view opens with at most one lede sentence (`--fs-lede`), then its content.
  The lede states a fact about the data, not a description of the view.

## Components

Every control is 30px high, so a row of them lines up. The primary button is
32px and stands alone.

**Button, primary.** 32px high, 0 12px padding, `--r-2`, `--ink` fill,
`--paper` text, 13px 600. Hover: `--ink-2` fill. One per view at most.

**Button, quiet.** 30px high, 0 10px padding, `--r-2`, 1px `--rule-strong`
outline, transparent fill, `--ink` text, 13px 500. Hover: `--wash` fill. A
quiet button that holds a choice (the Custom range once set) takes the
segmented control's chosen look. A copy action says "Copied" for 1.4s.

**Text field.** 30px high, 0 10px padding, `--r-2`, `--sheet` fill, 1px
`--rule-strong` outline, 13px. Placeholder in `--ink-3`. The search field has a
key hint, `/`, at its right end in `--ink-3`. Fields that take a log's own
text (search, trace id, times) are set in Xenon at `--fs-mono`; their
placeholders stay in the interface face.

**Segmented control** (time presets). 30px high, 1px `--rule-strong` outline,
`--r-2`, items 0 10px separated by 1px `--rule` lines. The chosen item has an
`--ink` fill and `--paper` text.

**Severity chips.** Four chips joined into one 30px control, like the
segmented one, each 0 10px, separated by 1px `--rule` lines. A 6 × 6px swatch
with `--r-1` sits before the word. The engine filters by a
minimum severity, so the chips show a threshold: choosing WARN lights WARN and
everything above it. A lit chip has its swatch filled with its severity colour,
`--ink` text and a `--wash` fill; an unlit chip has an outlined swatch and
`--ink-3` text. Pressing the lowest lit chip clears the threshold.

**Select** (service, host). A native `<select>` drawn as a text field 30px
high with a chevron icon, its label before it in the small-caps recipe.

**Shape filter.** When a shape narrows the logs, it sits in the query bar as a
30px chip: the label "Shape", the shape set as type, and a close button, on
`--sheet` with a 1px `--quad-rule` outline.

**Popover.** `--sheet` fill, 1px `--rule-strong` outline, `--r-2`, 12px
padding. Opens with `--dur-2` opacity; closes on Esc or a click outside.

**Log row.** 22px high (`--row-h`), one line, no wrapping. Columns: a 3px
severity mark, the time (mono, `--ink-3`), the severity word (11px 600 in its
colour, 6ch wide), the body (mono, `--ink`). The mark is drawn only for WARN
and above. Hover: `--wash`. Selected: `--select`. A body with more than one
line shows its first line and a `+N lines` note in `--ink-3`. Only text the
person typed is marked: a match is set in Xenon 600 on `--select` with `--r-1`
and a 1px `--quad-rule` outline, so it is visible without colour. The time
column is 12.5ch, or 19.5ch with the date when the window spans more than a
day.

**Detail panel.** 420px wide (`--detail-w`), 1px `--rule` on its left edge, `--paper` fill.
Header: severity word and full time. Then the body in a `--sheet` block with
`--fs-mono-read`, wrapped. Then fields as label (small caps) and value pairs,
88px label column, so a 32-character trace id fits on one line. Actions are
quiet buttons: Copy line, Copy as JSON, Open trace.

**Status line.** 28px, 12px `--ink-2`, items separated by 24px of space and
nothing else; each item is its own element. A link-styled switch between local
time and UTC sits before the engine version, which ends the line in `--ink-3`.

**Volume chart.** A 72px plot over a 20px axis, full width inside the gutters.
Bars are stacked from the baseline up: errors, then warnings, then the rest, so
errors share a baseline and compare across time. Stacked parts are separated
by 1px of `--paper`. Bars have 1px gaps when they are at least 3px wide. The
busiest bar is written at the top left in a sentence ("1,431 lines in the
busiest 2 minutes") in 12px `--ink-3`. Bars are a round width (30 seconds, 2
minutes, 3 hours, a day) that holds whole engine buckets, at most one bar per
4px. Ticks fall on whole
minutes, hours or days in 12px `--ink-3` tabular figures. Dragging across the
plot draws a `--select` band with 1px `--accent` edges; releasing zooms the
range to it, and "Zoom out" appears beside the count; a double-click also
zooms back out. Hovering shows a hairline and the bar's counts in a popover.

**Shape.** A log template set in Xenon. Fixed text is `--ink`. Each variable
part is a quad: an inline block 1.6ch wide at least, 0 3px padding, `--quad`
fill, 1px `--quad-rule` outline, `--r-1`, holding `∗` for any value or `#` for a
number-like value, in `--accent`. A quad's title says which.

**Coverage strip.** On Patterns, a 12px bar the width of the content: one
segment per shape for the ten largest, in order, widths proportional to their
share, separated by 2px of `--paper`; the first is `--ink`, the next nine
alternate `--ink-2` and `--bar-rest`; the remainder is a hatch of `--rule-strong`
on `--paper`. Hover names the shape; click narrows the logs to it.

**Tables** (services on Overview). Rows 32px with a `--rule` line under each;
column heads in the small-caps recipe; numbers right-aligned in tabular
figures. A rate bar is a 4px `--bar-rest` rule; an error-rate bar is
`--bar-error`.

**Waterfall.** One row per span, 28px. The left 300px holds the span name and
service, indented 12px per level. The right side is the time axis: a finished
span is a 10px bar in `--bar-rest` (`--bar-error` when its status is an error);
a span that never finished is an outlined bar that fades into the rule at its
open end. Log lines are 2px ticks on their span's row in their severity colour,
and are listed under the span when it is expanded, each with its offset from
the trace's start. A trace shorter than a millisecond is drawn on a 1ms axis,
since times are stored to the millisecond.

**Welcome.** With no store open, the view shows three log lines, a
`--rule-strong` hairline, and the one shape they share, followed by "stored
once": the product's idea in its own type. Then the lede, one sentence, the
Choose folder button, and recent stores as a ruled list.

## States

- **Loading.** A 2px `--accent` rule along the query bar's lower edge grows
  across the width while the engine runs. Results already shown stay and dim to
  60% opacity until the new ones replace them.
- **Empty.** Say what the search covered and offer the next step as a button: "No
  lines match in the last hour. The newest line is from 30 Jul, 23:59." with
  *Show the last hour of data* and *Clear filters*.
- **Error.** Say what happened and how to fix it, in the interface's voice.
  "This folder is not a logpress store. A store folder holds a file called
  meta.db." Engine messages are passed through as they are; they are already
  sentences.

## Copy

Sentence case everywhere except severity words. Plain verbs. A button says
what it does: *Choose folder*, *Copy line*, *Open trace*. The same action keeps
the same name across the app. No exclamation marks, no apologies, no "please".
Times are shown in the reader's local zone with the date when the range spans
more than a day; the detail panel also shows UTC.

## Icons

Drawn inline as SVG on a 16px grid with 1.5px strokes in `currentColor`, round
caps, no fills except the severity swatch. There are four: search, chevron,
theme (half-filled circle), close.

The app icon is `src-tauri/icons/icon.svg`: a paper card with three grey
impressions, a rule, and the shape they share in ink with two ledger-green
quads. The PNG, `.icns` and `.ico` files beside it are renderings of it at the
sizes `tauri.conf.json` lists; `npm run tauri icon` makes the set from a
1024px PNG of the SVG.

## Extending

A new view lives in `ui/js/views/<name>.js`, registers itself in
`ui/js/main.js`, and declares which query-bar filters apply to it. Before it
ships, check it against this file: tokens only, no new radius, no new depth, no
second accent, one lede at most, and a screenshot of it in both themes at
1280 × 800 and 720 × 480.
