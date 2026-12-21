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

Use the [print SVGs](print/) for printing or engraving. Each file has the same name and ink as its [screen reference](one-ink/).
The print copies use ordinary SVG strokes so tools that ignore non-scaling strokes preserve the intended weights at the declared size.

For example, the [black symbol](print/boxlite-icon-black.svg) has a 1 px front frame at 84 × 96 px.
Doubling the print size doubles the frame, dashes and gaps. Check the fine lines at the final physical size.

## Choosing a size

Measure the visible symbol height, excluding padding.

Leave at least one quarter of that height clear on every side of a standalone symbol or complete lockup.
A 32 px symbol needs 8 px around the artwork. Tabs, app tiles and navigation use their built-in padding.

| Placement | Artwork |
| --- | --- |
| Browser tabs and 16–23 px controls | The [frameless face](boxlite-favicon.svg) keeps the inner outline and eyes. Opaque panels separate the eyes from the tab strip. |
| App tiles | Place the [frameless face on dark indigo](sources/tile.svg) (`#282B42`). The touch icon is opaque to the edges. The plugin tile has transparent corners. |
| Navigation from 24 px | Use the flat symbol or lockup. Allow for padding when sizing the canvas. The dashboard uses a 28 px canvas and crops the name in compact mode. |
| Display from 72 px | Glass is optional. Fading rear edges and a faint reflection give the cube depth. The rear shading switches sides between themes to balance the light and dark faces. |

Use deep cyan `#003A53` for eyes and lettering on light surfaces and cyan `#00B0F2` on dark surfaces. Use gray `#657F90` for the light theme’s frame.

On framed drawings, keep the host frame at 1 CSS pixel and Scout’s outline at 1.5 CSS pixels.
The lighter frame keeps the focus on Scout as the logo grows. A 24 px symbol leaves each eye 1.53 px wide.

The [sidebar version](../../apps/dashboard/src/assets/boxlite-on-light.svg) includes padding for the compact crop.
Use the flat horizontal lockup for other placements with the name.

## Updating exports

Edit the joined top, outline, eyes and single-ink rear edges in [Scout’s master drawing](masters/scout.svg).
The [light](masters/glass-light.svg) and [dark](masters/glass-dark.svg) glass layers add reflections and rear edges behind that drawing.
The horizontal and stacked lockups use the paths from the [light](boxlite-word.svg) and [dark](boxlite-word-dark.svg) wordmarks.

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
