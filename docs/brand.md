# tape — brand guide

The identity is built on one object: **the cassette tape** — a device that
records a run once and plays it back identically, forever. Everything else in
the brand (the transport verbs, the timecode, the three lane colors, the label
stickers) comes from that object.

## Name & words

| | |
| --- | --- |
| Name | **tape** — lowercase, always. Never "Tape" mid-sentence, never "TAPE". |
| Tagline | **Record once. Replay forever. Diff what drifted.** |
| Short description | *The flight recorder for agent runs.* |
| One-liner | One binary, three layers, one timeline: LLM calls, MCP tool calls and HTTP traffic on the same tape. |
| Verbs | `rec` ⏺ · `play` ▶ · `diff` ⏩ · `ci` — these are real commands, so use them as verbs in copy: "record a run", "replay it offline", "diff what drifted". |

Voice: plain, confident, specific. Short declaratives. Name the concrete
thing (a step number, a tool call, an annotation) instead of adjectives. No
hype words, no exclamation marks.

## Palette

| Token | Hex | Role |
| --- | --- | --- |
| ink | `#0B0E13` | page field (deep, slightly blue black) |
| panel | `#0F141C` | panels, terminal cards |
| hairline | `#232B36` | 1px rules and borders |
| paper | `#E6EDF3` | primary text on ink |
| muted | `#8B949E` | secondary text |
| amber | `#F5B83D` → `#F2883D` | the signal: wordmark, REC, primary accent (gradient, 135°) |
| ember | `#FF5A4D` | the playhead and the REC dot — used only for "this is the moment" |
| violet | `#B69CFF` | the `mcp` layer |
| sky | `#79C0FF` | the `http` layer |
| label | `#EFE6D0` on `#1A1408` | cassette-label stickers: the install command, drift callouts |

Rule of restraint: **amber is the only brand color**. Layer colors appear only
on layer data (timeline lanes, event rows). Ember marks exactly one thing per
composition — the playhead. Label paper is the one warm surface; never use it
as a page background.

## Typography

| Role | Face | Notes |
| --- | --- | --- |
| Wordmark | JetBrains Mono / Cascadia Code / Consolas, 800, tracking −3% | lowercase, amber gradient; the `a` and `e` carry the tape-round shapes |
| Display (web) | Bricolage Grotesque, 600–800 | tight leading (0.95), large sizes only |
| Body (web) | Instrument Sans, 400–600 | measure ≤ 68ch |
| Terminal / code / timecode | IBM Plex Mono, 400–600 | 13–14px in cards, 12px for timecodes |

SVG assets use system mono stacks (`'JetBrains Mono','Cascadia Code',Consolas,ui-monospace,monospace`)
so they render identically on GitHub without webfonts.

## Mark

The mark is a cassette: amber-gradient body, two reels, a dashed tape line,
**three layer dots** (amber / violet / sky), a red REC dot, and the cassette's
bottom edge. It reads at 32px (favicon) and at 300px.

Assets in [`docs/assets/`](assets/):

| File | Use |
| --- | --- |
| `mark.svg` | square mark (avatar, app icon) |
| `favicon.svg` | 64px simplified mark for the landing page |
| `logo.svg` | mark + wordmark + "flight recorder for agent runs" (840×220) |
| `banner.svg` | README hero: wordmark + tagline + the multi-track timeline (1280×360) |
| `social.svg` | social / Open Graph card (1280×640) |
| `../demo.svg` | terminal demo rendered from real `tape` output (`scripts/make_demo_svg.py`) |

Clear space around the mark: half the cassette height. Minimum wordmark
height: 24px. Don't recolor the reels, don't drop or reorder the three layer
dots, don't put the mark on label paper.

## The signature graphic: three lanes, one playhead

The one graphic that should appear everywhere: **three horizontal lanes — llm
(amber), mcp (violet), http (sky) — on a shared time axis, with a single ember
playhead**. Drift is a cassette-label sticker crossed by the playhead:

```
第 4 步 tool call 参数变了      ← amber border, label paper
第 7 步最终答案漂移
```

These sticker sentences are the product's own output (the `tape ci` summary
line), always in Chinese on artifacts: `第 N 步 <drift>`.

## Motion

One motion only: the playhead sweeps along the time axis (9s, ease-in-out,
alternating). Nothing else animates in. `prefers-reduced-motion: reduce`
freezes it.

## Files

- Landing page: [`docs/index.html`](index.html) (GitHub Pages)
- README: [`README.md`](../README.md) · [`README.zh-CN.md`](../README.zh-CN.md)
