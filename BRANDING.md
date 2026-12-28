# Wisp Branding & Identity Guide

> **A little wandering light shows you exactly where it’s going, then gets out of your way.**

This guide documents Wisp’s visual identity, 2D vector logo family, 3D cel-shaded mascot, colour tokens, typography, and desktop usage rules for the files installed in `assets/` and `assets/brand/`.

![Wisp Brand Foundation — Day and Night](assets/brand/Wisp-foundation.png)

---

## 1. The Mascot

Wisp’s mascot is a quiet, cute, slightly eerie floating light spirit built from a single consistent silhouette shared across the 2D vector marks and the 3D cel-shaded avatar:

- **Body:** A plump round-ish orb sweeping diagonally up-and-back into two curved, pointed flame tails separated by a clean crescent split-wake notch.
- **Detached trailing sliver:** One slender, diagonally angled wisp shard floating cleanly behind and below the secondary tail.
- **Detached mitten hands:** Two compact, rounded, two-lobed mitten paws floating cleanly off the body at uneven heights, with the near hand noticeably larger in three-quarter perspective.
- **Face:** Two solid dark pine-black (`#0c1f17`) vertical oval eyes turned slightly off-centre. Completely **mouthless**, with no eyebrows, pupils, anime eye glints, or blush.
- **Shading:** Quantized three-value diffuse cel-shading (`#6ce5b5` lit mint, `#199781` mid teal, `#115655` deep shadow teal) plus one small, crisp, hard-edged highlight (`#e8fdf5`) on the upper forehead dome—**no soft gradients between bands**.

**Avoid:** stock AI sparkles, purple gradients, glowing energy balls, generic bedsheet ghosts, cartoonish ink outlines, extra background tiles behind the launcher icon, or stretched proportions.

---

## 2. Asset Inventory

All vector marks use self-contained SVG Tiny 1.2 paths with **no embedded rasters, no `<clipPath>`, and no runtime font dependencies**, so they render identically across `librsvg`/GTK4, `QtSvg`/Quickshell, Inkscape, and web browsers. The mascot artwork is hand-built cubic Bézier paths; the `"Wisp"` wordmark paths are extracted directly from the official **Lilita One Regular** font outlines with optical kerning.

| File | Native size | Purpose & Repo Wiring |
|---|---|---|
| [`assets/wisp.svg`](assets/wisp.svg) | `128×128` | Primary desktop launcher / app icon (includes 4 px `#115655` lower GNOME depth profile). Embedded in `wisp-app` ([`crates/wisp-app/src/pages.rs`](crates/wisp-app/src/pages.rs)) and installed to `/usr/share/icons/hicolor/scalable/apps/wisp.svg` by [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD). |
| [`assets/wisp-symbolic.svg`](assets/wisp-symbolic.svg) | `16×16` | Simplified monochrome GNOME symbolic icon (`#2e3436`, single `evenodd` path) designed for host desktop recolouring. Installed to `/usr/share/icons/hicolor/symbolic/apps/wisp-symbolic.svg`. |
| [`assets/brand/symbol.svg`](assets/brand/symbol.svg) | `64×64` | Standalone full-colour 2D vector mascot mark (use alone below `100 px` wide). |
| [`assets/brand/wordmark.svg`](assets/brand/wordmark.svg) | `145×76` | Official `"Wisp"` wordmark set in **Lilita One Regular** outlines (`#0c1f17`, light surfaces). |
| [`assets/brand/wordmark-dark.svg`](assets/brand/wordmark-dark.svg) | `145×76` | Official `"Wisp"` wordmark set in **Lilita One Regular** outlines (`#eef6f2`, dark surfaces). Embedded as the sidebar wordmark in `wisp-app` ([`crates/wisp-app/src/pages.rs`](crates/wisp-app/src/pages.rs)). |
| [`assets/brand/lockup.svg`](assets/brand/lockup.svg) | `219×76` | Primary horizontal lockup for **light** surfaces (mascot + `#0c1f17` Lilita One wordmark). |
| [`assets/brand/lockup-dark.svg`](assets/brand/lockup-dark.svg) | `219×76` | Horizontal lockup for **dark** surfaces (mascot + `#eef6f2` Lilita One wordmark). |
| [`assets/brand/one-colour.svg`](assets/brand/one-colour.svg) | `219×76` | Single-ink (`#0c1f17`) monochrome lockup for print, embossing, or single-colour contexts. |
| [`assets/brand/cursor.svg`](assets/brand/cursor.svg) | `40×40` | Static pointer cursor with exact hotspot at **`(3, 3)`** and a double contrast rim (`#ffffff` outer, `#0c1f17` inner) for unpredictable desktop wallpapers. |
| [`assets/brand/fonts/LilitaOne-Regular.ttf`](assets/brand/fonts/LilitaOne-Regular.ttf) | — | Official upstream Lilita One Regular font source (SIL OFL 1.1; license bundled in [`assets/brand/fonts/OFL.txt`](assets/brand/fonts/OFL.txt)). |
| [`assets/brand/wisp.css`](assets/brand/wisp.css) | — | Reference semantic CSS tokens (sRGB hex fallbacks + OKLCH source values) for light and dark themes. |
| [`assets/brand/Wisp-foundation.png`](assets/brand/Wisp-foundation.png) | `1000×650` | Day / Night identity overview specimen. |
| [`assets/brand/github-social-preview.png`](assets/brand/github-social-preview.png) | `1280×640` | GitHub repository social preview banner (2:1 OpenGraph card for Settings → General → Social preview). |
| [`assets/brand/github-icon.png`](assets/brand/github-icon.png) | `512×512` | Square GitHub avatar/icon (circle-crop-safe mascot on Night Ink `#08150f`). |
| [`assets/brand/avatar/`](assets/brand/avatar/) | `1024×1024` + WebGL2 | Approved V2 3D cel-shaded avatar renders (light, dark, 4-angle fixed-camera key-light rotation proof, 128–32 px scale check), interactive browser viewer (`wisp-avatar-3d.html`), and reproducible 3D SDF renderer (`render_wisp.py`). |

### Usage Rules
- **Clearspace:** Leave at least the height of the lowercase `i` dot plus its gap around any lockup or standalone symbol.
- **Minimum lockup width:** Below `100 px` wide, drop the wordmark and use `assets/brand/symbol.svg` (or `assets/wisp-symbolic.svg` at `16 px`).
- **Launcher icon:** Use `assets/wisp.svg` free-standing without adding a rounded square tile, drop shadow, or glow.
- **Pointer hotspot:** When scaling or moving `cursor.svg`, keep the leading point anchored strictly at `(3, 3)`.

---

## 3. Colour System

### Mascot Cel-Shading Ramp (Decorative Artwork)

Strictly discrete flat bands—no smooth gradients between diffuse steps:

| Band | Hex | Role |
|---|---|---|
| Highlight | `#e8fdf5` | Single small hard-edged specular oval on upper forehead dome |
| Lit | `#6ce5b5` | Primary illuminated mint surfaces (orb, upper flame sweep, hands, sliver) |
| Midtone | `#199781` | Secondary diffuse band curving across the flank, fork underside, and lower belly |
| Shadow | `#115655` | Deep underside shadow crescent and 4 px launcher icon depth profile |
| Eyes / Inner Rim | `#0c1f17` | Solid matte vertical oval eyes and dark inner cursor rim |

### Semantic UI Tokens (`assets/brand/wisp.css`)

UI tokens meet a minimum **6.45:1** text contrast and **4.05:1** functional edge contrast across tested pairings. Always pair state colours with explicit text labels or distinct icons/poses (red and green converge under protanopia and deuteranopia).

| Token | Light (sRGB) | Light (OKLCH) | Dark (sRGB) | Dark (OKLCH) | Usage |
|---|---|---|---|---|---|
| `--wisp-base` | `#f3faf7` | `oklch(0.98 0.009 165)` | `#08150f` | `oklch(0.18 0.022 165)` | Primary window background |
| `--wisp-panel` | `#e3efe9` | `oklch(0.94 0.015 165)` | `#11221b` | `oklch(0.235 0.027 165)` | Cards, sidebar rails, elevated surfaces |
| `--wisp-edge` | `#63776e` | `oklch(0.55 0.027 165)` | `#7c968a` | `oklch(0.65 0.035 165)` | Borders and required outlines |
| `--wisp-secondary` | `#3f584c` | `oklch(0.435 0.035 165)` | `#abc3b7` | `oklch(0.795 0.03 165)` | Captions, metadata, helper labels |
| `--wisp-text` | `#0c1f17` | `oklch(0.22 0.03 165)` | `#eef6f2` | `oklch(0.965 0.01 165)` | Primary body and heading text |
| `--wisp-accent` | `#016044` | `oklch(0.435 0.091 165)` | `#6ce5b5` | `oklch(0.84 0.13 165)` | Primary actions (filled buttons take `--wisp-base` labels) |
| `--wisp-error` | `#a01722` | `oklch(0.455 0.17 24)` | `#ffa09a` | `oklch(0.8 0.114 24)` | Errors and destructive states (filled buttons take `--wisp-base` labels) |

---

## 4. Typography

### Brand Wordmark Typeface (Logo Only)

**Lilita One Regular** is Wisp’s official wordmark typeface, reserved **exclusively** for the title-case `"Wisp"` brand wordmark and lockups:

- **Source:** [Google Fonts — Lilita One](https://fonts.google.com/specimen/Lilita+One) ([`google/fonts/ofl/lilitaone`](https://github.com/google/fonts/tree/main/ofl/lilitaone)), bundled in [`assets/brand/fonts/LilitaOne-Regular.ttf`](assets/brand/fonts/LilitaOne-Regular.ttf).
- **Rendering rules:** Always render in title case (`Wisp`) with solid fills (`#0c1f17` on light, `#eef6f2` on dark)—never add outlines, gradients, drop shadows, or synthetic faux-bolding. Production SVG assets convert the exact font outlines to paths with optical kerning (`W–i: -24`, `i–s: -18`, `s–p: +6` in 1000 UPM units) so the wordmark renders identically without requiring font installation.
- **Do not use Lilita One for UI copy, headings, buttons, or terminal text.**

### Interface & Command Typography

Both UI typefaces are licensed under **SIL OFL 1.1** (retain license notices if bundled). Respect desktop scaling and fall back to native Linux system fonts when not bundled.

| Role | Font | Size / Line height | Weight | Fallbacks |
|---|---|---|---|---|
| Wordmark (logo only) | Lilita One | Vector outlines (`wordmark*.svg`) | `400` | Always use the official SVG outlines |
| Display | DM Sans | `42 / 48 px` | `700` | Adwaita Sans, Cantarell, sans-serif |
| Window heading | DM Sans | `21 / 28 px` | `700` | Adwaita Sans, Cantarell, sans-serif |
| HUD and action | DM Sans | `14 / 20 px` | `700` | Adwaita Sans, Cantarell, sans-serif |
| Settings | DM Sans | `13 / 19 px` | `400` | Adwaita Sans, Cantarell, sans-serif |
| Secondary label | DM Sans | `12 / 18 px` | `400` | Adwaita Sans, Cantarell, sans-serif |
| Terminal & command | DM Mono | `13 / 20 px` | `400` | Adwaita Mono, DejaVu Sans Mono, monospace |

---

## 5. 3D Avatar & Desktop Overlay Guidelines

- **Camera & pose:** Elevated top-down three-quarter desktop avatar angle (Club Penguin–style vantage point) hovering over a flat contact shadow in standalone renders; in the live desktop overlay, use a crisp double sticker outline rather than a dark ground shadow so underlying text stays legible.
- **Interactive inspection:** Open [`assets/brand/avatar/wisp-avatar-3d.html`](assets/brand/avatar/wisp-avatar-3d.html) in any WebGL2-capable browser to orbit the 3D SDF model, rotate the key light with the camera fixed (verifying that the quantized cel terminators follow the 3D volume), toggle light/dark surfaces, and export PNGs. Re-render static proofs with `python3 assets/brand/avatar/render_wisp.py`.
- **Live overlay rig:** [`ui/WispAvatar.qml`](ui/WispAvatar.qml) animates the mascot and [`ui/wisp.frag`](ui/wisp.frag) draws it. It has larger eyes than the static marks so expressions read at desktop size. Mint is the default and `wisp color` changes it.

  | Wisp is | Pose | Face |
  |---|---|---|
  | Listening | `listening`, stretches with the microphone | curious |
  | Turning speech into text | `transcribing` | focused |
  | Thinking | `thinking` | confused |
  | Moving, clicking or dragging | `fly`, `press`, `rightPress`, `drag`, `scroll` | focused or curious |
  | Opening an app | `launch` | surprised |
  | Waiting | `waiting` | sleepy |
  | Done | `done` | happy |
  | Error | `error` | hurt |
  | Observing or using the keyboard | `hold`, completely still | neutral |

  The `worried` face is available but no daemon state uses it yet. Stopping hides the mascot.
- **Add an emotion:** add a row to `faces` in `WispAvatar.qml`, then name it in a pose. Preview it with `qml probes/avatar.qml` and run `probes/avatar.py sheet.png` to check clipping, the still pose and tip accuracy. After editing `wisp.frag`, run `ui/build-shaders.sh`.
- **Overlay safety invariants:**
  - Always distinguish states by pose/face and explicit text labels, never by colour alone.
  - Keep **Stop** visible, clickable, and stationary while the agent is busy; keep the overlay click-through with no keyboard focus.
  - Respect `WISP_REDUCED_MOTION=1` with static poses and direct target placement (no bobbing, trails, or ripples).
  - Hold animation still during the `"observing"` phase so `wispd`’s screenshot-diff check (`crates/wispd/src/engine/drive.rs`) never mistakes mascot movement for a desktop change, and anchor clicks/drags on the leading tip so the mascot body never hides the target.

---

## 6. Voice & UI Copy

Keep Wisp literal, calm, and transparent about what it actually observed:

- **One-line description:** *Wisp lets you speak or type a goal and watch it work on your Linux desktop.*
- **Prefer observed facts over assumed outcomes:** Say *"I clicked Open"* rather than claiming a file opened unless verified. Use *"Task ended. Check the result."* when completion is unverified.
- **Keep Stop literal:** Clearly state that Stop cancels pending actions and releases held input, but cannot undo input already delivered or recall screenshots already sent.
- **Short labels, nearby helper text:** Keep button labels tight (e.g., *Check model list*, *Save and reload*, *Tap to record* / *Tap to send*) and place side-effect notes in adjacent helper copy.

---

## 7. Licensing

Wisp’s source code is dual-licensed under **MIT OR Apache-2.0** (`LICENSE-MIT`, `LICENSE-APACHE`).

- **Lilita One Regular** (`assets/brand/fonts/LilitaOne-Regular.ttf`) is Copyright © 2011 Juan Montoreano (`juan@remolacha.biz`), with Reserved Font Name `Lilita`, licensed under the **SIL Open Font License, Version 1.1** ([`assets/brand/fonts/OFL.txt`](assets/brand/fonts/OFL.txt)). Retain the license notice when redistributing the font file.
- Original mascot artwork terms and name/logo trademark usage guidelines are maintained separately by the repository owner—do not assume third-party trademark clearance has been performed without checking the release checklist.
