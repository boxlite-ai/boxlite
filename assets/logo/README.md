## TL;DR

Use the flat Scout symbol by default, the frameless face in tabs and small tiles, and glass for large displays.

## BoxLite logo

Scout is the cyan cube with two upright eyes. The outer cube represents the host. Scout represents the Box running inside it.

| Placement | Light background | Dark background |
| --- | --- | --- |
| Primary symbol | [Flat](boxlite-symbol.svg) | [Flat](boxlite-symbol-dark.svg) |
| Flat horizontal | [SVG](boxlite-flat-lockup.svg) · [PNG](boxlite-flat-lockup.png) | [SVG](boxlite-flat-lockup-dark.svg) · [PNG](boxlite-flat-lockup-dark.png) |
| Flat stacked | [SVG](boxlite-flat-lockup-stacked.svg) · [PNG](boxlite-flat-lockup-stacked.png) | [SVG](boxlite-flat-lockup-stacked-dark.svg) · [PNG](boxlite-flat-lockup-stacked-dark.png) |
| Display symbol | [Glass](boxlite-icon.svg) | [Glass](boxlite-icon-dark.svg) |
| Display with name | [Horizontal](boxlite-lockup.svg) · [Stacked](boxlite-lockup-stacked.svg) | [Horizontal](boxlite-lockup-dark.svg) · [Stacked](boxlite-lockup-stacked-dark.svg) |
| Name only | [Wordmark](boxlite-word.svg) | [Wordmark](boxlite-word-dark.svg) |
| Single-ink reference | [Black symbol](one-ink/boxlite-icon-black.svg) · [Horizontal](one-ink/boxlite-lockup-black.svg) · [Stacked](one-ink/boxlite-lockup-stacked-black.svg) | [White symbol](one-ink/boxlite-icon-white.svg) · [Horizontal](one-ink/boxlite-lockup-white.svg) · [Stacked](one-ink/boxlite-lockup-stacked-white.svg) |
| Single-ink face | [Black](one-ink/boxlite-favicon-black.svg) | [White](one-ink/boxlite-favicon-white.svg) |

The single-ink symbol and lockups use 0.65 px dashed rear edges and a solid 1 px front frame.
The first dash starts partway through the pattern so each rear edge has a gap even at 24 px.

## Single-ink printing

Use the [files ending in `-print.svg`](print/) for printing or engraving. Use the [single-ink references](one-ink/) on screen.

Print strokes scale with the artwork. The [black symbol](print/boxlite-icon-black-print.svg) has a 1 px front frame at 84 × 96 px.

Ask your printer for the minimum line width. For a **0.10 mm** limit, use these minimum widths for the full SVG, keeping its proportions.

| Artwork | Thinnest stroke | Minimum width |
| --- | --- | ---: |
| [Symbol](print/boxlite-icon-black-print.svg) | Rear dashes, 0.65 px | 13 mm |
| [Horizontal lockup](print/boxlite-lockup-black-print.svg) | Rear dashes, 0.65 px | 47 mm |
| [Stacked lockup](print/boxlite-lockup-stacked-black-print.svg) | Rear dashes, 0.65 px | 25 mm |
| [Frameless face](print/boxlite-favicon-black-print.svg) | Scout outline, 1 px | 2 mm |

Multiply the declared SVG width by the printer’s limit and divide by the thinnest stroke, then round up.
For the horizontal lockup, 304 px × 0.10 mm ÷ 0.65 px gives 46.77 mm, or 47 mm.

These widths cover stroke thickness alone. Proof the eyes and gaps at the final size, especially for white ink and engraving.

## Choosing a size

Measure the visible symbol height, excluding padding.

Leave at least one quarter of that height clear on every side of a standalone symbol or complete lockup.
A 32 px symbol needs 8 px around the artwork. Tabs, app tiles and navigation use their built-in padding.

| Placement | Artwork |
| --- | --- |
| Browser tabs and 16–23 px controls | The [frameless face](boxlite-favicon.svg) keeps the inner outline and eyes. Opaque panels separate the eyes from the tab strip. |
| App tiles | Place the [frameless face on dark indigo](sources/tile.svg) (`#282B42`). The touch icon is opaque to the edges. The plugin tile has transparent corners. |
| Navigation from 24 px | Use the flat symbol or lockup. Allow for padding when sizing the canvas. The Console displays Scout at 32 px beside the wordmark and organization. |
| Display from 72 px | Glass is optional. Fading rear edges and a faint reflection give the cube depth. The rear shading switches sides between themes to balance the light and dark faces. |

Use deep cyan `#003A53` for eyes and lettering on light surfaces and cyan `#00B0F2` on dark surfaces. Use gray `#657F90` for the light theme’s frame.

On framed drawings, keep the host frame at 1 CSS pixel and Scout’s outline at 1.5 CSS pixels.
The lighter frame keeps the focus on Scout as the logo grows. A 24 px symbol leaves each eye 1.53 px wide.

[Console navigation](../../apps/dashboard/README.md#console-navigation) places the organization below the name.
The exporter copies both wordmark SVGs into the dashboard so the header can align the name independently of Scout.
For a centered name beside Scout, use the flat horizontal lockup, as in [account setup](../../apps/dashboard/src/components/SetupLayout.tsx).

## Updating exports

Edit the joined top, outline, eyes and single-ink rear edges in [Scout’s master drawing](masters/scout.svg).
The [light](masters/glass-light.svg) and [dark](masters/glass-dark.svg) glass layers add reflections and rear edges behind that drawing.
The horizontal and stacked lockups use the paths from the [light](boxlite-word.svg) and [dark](boxlite-word-dark.svg) wordmarks.

Use unitless, nonnegative decimals for stroke widths and dash offsets. Separate dash lengths with single spaces, as in `stroke-dasharray="4 2"`.
The exporter rejects unsupported lengths to prevent mixed units in print files.

Use the SVGs for flexible sizes. The PNGs preserve the intended frame at the layout sizes below. White-background variants end in `-onwhite.png`.

| Source | Layout in CSS pixels | Export |
| --- | --- | --- |
| Primary symbol | 48 × 48 | 4× |
| Display symbol | 84 × 96 | 4× |
| Horizontal lockup | 304 × 96 | 4× |
| Stacked lockup | 161 × 144 | 4× |
| [README banners](sources/) | 560 × 142 | 2× |
| [Account link](sources/account-link.svg), [login](sources/login.svg), [invitation](sources/invitation.svg) | 115 × 36, 304 × 96, 103 × 32 | 2× |
| Touch icon and plugin tile | 60 × 60, 32 × 32 | 3×, 16× |

From the repository root, use Node.js 22+ and Inkscape 1.4.3 to render into an empty directory.

```sh
node --test assets/logo/tests/strokes.test.mjs
out="$(mktemp -d)"
node assets/logo/export.mjs "$out"
```

The output mirrors repository paths. Inspect the PNGs at their layout sizes and copy the generated files together.
The [placement SVGs](sources/), dashboard and CLI artwork, and single-ink drawings all come from the exporter.

The renderer converts CSS stroke widths to SVG units before applying export density. A 4× lockup carries four image pixels per 1 px frame.

Follow the [login branding guide](../../apps/infra/auth0/branding/README.md#runtime-contract) for new content hashes. Preserve published image URLs.

Both consoles declare `/favicon.ico` before the adaptive SVG for older browsers.
The exporter packages transparent light-theme PNGs at 16, 32 and 48 px into both ICOs.
Run `make test:apps:dashboard FILTER='BoxLite artwork'` to check [geometry and sizes](../../apps/dashboard/src/assets/tests/Scout.test.ts) and [consumer copies](../../apps/dashboard/src/assets/Logo.test.tsx).
