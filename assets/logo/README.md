## TL;DR

Use the flat Scout symbol by default, the frameless face in tabs and small tiles, and glass for large displays.

## BoxLite logo

Scout is the cyan cube with two upright eyes. The outer cube represents the host. Scout represents the Box running inside it.

| Placement | Light background | Dark background |
| --- | --- | --- |
| Primary symbol | [Flat](boxlite-symbol.svg) | [Flat](boxlite-symbol-dark.svg) |
| Navigation with name | [Flat lockup](../../apps/dashboard/src/assets/boxlite-on-light.svg) | [Flat lockup](../../apps/dashboard/src/assets/boxlite-on-dark.svg) |
| Display symbol | [Glass](boxlite-icon.svg) | [Glass](boxlite-icon-dark.svg) |
| Display with name | [Horizontal](boxlite-lockup.svg) · [Stacked](boxlite-lockup-stacked.svg) | [Horizontal](boxlite-lockup-dark.svg) · [Stacked](boxlite-lockup-stacked-dark.svg) |
| Name only | [Wordmark](boxlite-word.svg) | [Wordmark](boxlite-word-dark.svg) |
| Single-ink reference | [Black symbol](one-ink/boxlite-icon-black.svg) · [Lockup](one-ink/boxlite-lockup-black.svg) | [White symbol](one-ink/boxlite-icon-white.svg) · [Lockup](one-ink/boxlite-lockup-white.svg) |
| Single-ink face | [Black](one-ink/boxlite-favicon-black.svg) | [White](one-ink/boxlite-favicon-white.svg) |

Use the single-ink reference to check the silhouette or prepare solid printing and engraving. Check stroke widths at the final physical size.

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
The thinner frame keeps the focus on Scout’s eyes as the logo grows.

## Updating exports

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

The output mirrors repository paths. Inspect the PNGs at their layout sizes and copy the intended files, including the dashboard symbol SVGs.

The renderer converts CSS stroke widths to SVG units before applying export density. A 4× lockup carries four image pixels per 1 px frame.

Follow the [login branding guide](../../apps/infra/auth0/branding/README.md#runtime-contract) for new content hashes. Preserve published image URLs.

- Copy the adaptive favicon to the [dashboard](../../apps/dashboard/public/icon.svg) and [CLI](../../src/cli/web/favicon.svg). The [artwork tests](../../apps/dashboard/src/assets/Logo.test.tsx) compare all three files.
- Export the light favicon to a transparent ICO at 16, 32 and 48 px. Keep the [dashboard](../../apps/dashboard/public/favicon.ico) and [CLI](../../src/cli/web/favicon.ico) copies identical.
- Both consoles declare `/favicon.ico` with `sizes="32x32"` before the adaptive SVG for older browsers.
