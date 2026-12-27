# Landing Page Template

Canonical structure and design system ("graphite") for `docs/index.html`. When regenerating, edit the existing page and keep what is described here.

## Design principles

A precision instrument: calm, dense, technical. Cool neutral grays, **one** accent (signal teal), and status colors (critical red, warning amber, healthy green) only where they mean status. Status is always a marker (`!!`, `!`, `✓`) as well as a color.

## Structure

```
head    meta, Open Graph, favicon, inline mode script (before first paint), fonts, <style>
header  logo, nav (Features, Install, Keys, Headless, CI/CD, AI Agents, GitHub), Light/Dark/System toggle
main
  .hero            tagline, install command + copy, Download/Documentation, physics simulation
  #features        card grid; the Themes card spans the row and lists theme swatches
  #terminal-demo   typed terminal mock ending in a `cluster verify` verdict
  #install         quick install, build from source
  #keys            navigation, actions, pod detail, timeline
  #headless        status, incidents, pods/nodes, logs, health check script
  #cicd            GitHub Actions snippet, exit code table
  #mcp             LAST: server, client configs, tools, example queries
footer  license and links
script  theme toggle, copy buttons, scroll reveal, terminal, simulation
```

## Color tokens

Define every color as a custom property. Dark values appear twice (the `prefers-color-scheme` block and `:root[data-theme="dark"]`); keep them identical. Code and terminal panels are dark in both modes and use the `--code-*` tokens.

### Light
```css
--bg: #f5f6f8;
--surface: #ffffff;
--surface-2: #eaecf0;
--text: #14171b;
--text-2: #3c434c;
--text-muted: #565e68;
--line: #d6dae0;
--line-strong: #78818c;
--accent: #006a75;
--accent-hover: #00535c;
--on-accent: #ffffff;
--crit: #b01e2b;
--warn: #855000;
--ok: #16683a;
--code-bg: #171a1f;
--code-text: #e6e9ed;
--code-muted: #a0a8b3;
--code-line: #68727e;
--code-accent: #58d5de;
--code-ok: #6fdc9d;
--code-warn: #f2bd5c;
--shadow: rgba(20, 23, 27, 0.12);
```

### Dark
```css
--bg: #0e1013;
--surface: #15181c;
--surface-2: #1e2228;
--text: #eef0f3;
--text-2: #c2c8d0;
--text-muted: #969ea9;
--line: #2b3138;
--line-strong: #6a737f;
--accent: #45ced8;
--accent-hover: #79e0e7;
--on-accent: #04171a;
--crit: #ff7d83;
--warn: #efb24c;
--ok: #5ccf8e;
--code-bg: #090b0d;
--code-text: #e2e6ea;
--code-muted: #949da8;
--code-line: #5f6975;
--code-accent: #58d5de;
--code-ok: #6fdc9d;
--code-warn: #f2bd5c;
--shadow: rgba(0, 0, 0, 0.45);
```

`--line` is decorative only. Anything that identifies a control uses `--line-strong` (3:1) or `--code-line` on code panels.

## Typography

- Geist for text, Geist Mono for code, labels, buttons and data; `font-variant-numeric: tabular-nums` for numbers
- h1 `clamp(2.4rem, 5.6vw, 3.9rem)`, h2 `clamp(1.75rem, 3.6vw, 2.5rem)`, mono uppercase eyebrow above each h2

## Motion and physics

- Easing: `--spring` (bouncy) and `--spring-soft`, both `linear()` spring curves with `cubic-bezier` fallbacks
- Scroll reveal: add `class="reveal"`; an IntersectionObserver staggers them. Animate only `transform` and `opacity`. Content is visible without JavaScript
- Hero simulation (`<canvas id="sim">`): 3 nodes, 18 pods; springs, pod repulsion, damping, pointer push, drag and fling. Semi-implicit Euler at a fixed 1/120 s step, frame `dt` clamped to 0.05 s. A pod periodically fails and is rescheduled; the same story is written below the canvas
- Pause the simulation and terminal when paused by the user, offscreen or in a hidden tab; keep frame work under 2 ms
- `prefers-reduced-motion: reduce`: one settled static frame, no reveal movement, terminal shows final text. The hero button then reads "Play motion" so motion stays opt-in

## Accessibility

- Landmarks, skip link, visible focus rings, every control reachable and operable by keyboard
- Canvas has `role="img"` and an `aria-label`; motion never carries information that is not also text
- Copy results are announced through `#copy-status`

## Responsive

- 900px: hero becomes one column
- 760px: header stops being sticky and nav links wrap to their own row
- No horizontal page scroll from 320px up; long code scrolls inside its own block

## Meta Tags Template

```html
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>cluster-cli - Kubernetes Cluster Health Monitoring TUI</title>
<meta name="description" content="A fast, interactive terminal UI for monitoring Kubernetes cluster health in real-time. Built in Rust with ratatui.">
<link rel="canonical" href="https://sharat.github.io/cluster-cli/">

<!-- Open Graph -->
<meta property="og:type" content="website">
<meta property="og:url" content="https://sharat.github.io/cluster-cli/">
<meta property="og:title" content="cluster-cli - Kubernetes Cluster Health Monitoring TUI">
<meta property="og:description" content="A fast, interactive terminal UI for monitoring Kubernetes cluster health in real-time.">
<meta property="og:image" content="https://sharat.github.io/cluster-cli/images/screenshot.png">

<!-- Twitter -->
<meta property="twitter:card" content="summary_large_image">
<meta property="twitter:url" content="https://sharat.github.io/cluster-cli/">
<meta property="twitter:title" content="cluster-cli - Kubernetes Cluster Health Monitoring TUI">
<meta property="twitter:description" content="A fast, interactive terminal UI for monitoring Kubernetes cluster health in real-time.">
<meta property="twitter:image" content="https://sharat.github.io/cluster-cli/images/screenshot.png">

<!-- Favicon -->
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'><text y='0.9em' font-size='90'>⎈</text></svg>">
```

## Contrast requirements

WCAG 2.2 AA in **both** modes: text 4.5:1, large text and UI components 3:1. Recompute every affected token pair with a script when a color changes and put the table in the PR.

## Notes

- **Self-contained**: all CSS and JS inline; Google Fonts is the only external request
- **No dependencies**: no frameworks or animation libraries
- **Single file**, served by GitHub Pages under `/cluster-cli/`
- Never document a flag, key or tool that does not exist in the code
