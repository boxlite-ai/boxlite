## TL;DR

Use the glass logo for display, the simpler framed drawing for navigation and the frameless face for browser tabs.

## BoxLite logo

Scout is BoxLite's mascot, the cyan cube with two upright eyes. The outer cube represents the host and Scout represents the Box running inside it.

| Placement | Light background | Dark background |
| --- | --- | --- |
| Symbol | [Icon](boxlite-icon.svg) | [Icon](boxlite-icon-dark.svg) |
| Horizontal logo | [Lockup](boxlite-lockup.svg) | [Lockup](boxlite-lockup-dark.svg) |
| Centered logo | [Stacked](boxlite-lockup-stacked.svg) | [Stacked](boxlite-lockup-stacked-dark.svg) |
| Name only | [Wordmark](boxlite-word.svg) | [Wordmark](boxlite-word-dark.svg) |
| Single ink | [Black](one-ink/boxlite-lockup-black.svg) | [White](one-ink/boxlite-lockup-white.svg) |

Each display SVG also has a transparent PNG. The `-onwhite.png` exports include a white background.

Use the [single-ink SVGs](one-ink/) for solid printing or engraving. Check stroke widths at the final physical size.

## Choosing a size

Choose by the height of the symbol on screen, excluding padding. Keep the frame at 1 CSS pixel and the inner outline at 1.5 CSS pixels on framed drawings.

| Placement | Artwork |
| --- | --- |
| Display, from 72 px | Glass. The rear edges fade behind Scout and a faint cyan reflection separates the inner cube from the floor. |
| Navigation, 24–71 px | [Framed artwork](../../apps/dashboard/src/assets/Logo.tsx) with larger eyes and no glass. Padding keeps the symbol still when the sidebar hides the name. |
| Small controls, 16–23 px, and browser tabs | [Frameless face](boxlite-favicon.svg). Opaque panels keep the eyes legible when the tab strip and system themes differ. |

Use deep cyan `#003A53` for eyes and lettering on light surfaces and cyan `#00B0F2` on dark surfaces. The light theme uses a gray frame.

Compare the [light, dark and single-ink artwork](../../apps/dashboard/review-assets/scout-comparison.png), [sidebar crops](../../apps/dashboard/review-assets/scout.png) and [small icons on different backgrounds](../../apps/dashboard/review-assets/scout-review.png).

## Updating exports

- Keep SVG strokes non-scaling. Render the [README banners](../../.github/assets/) at 560×142 CSS pixels with a 2× device scale. The files measure 1120×284 pixels and the frame spans two image pixels.
- Follow the [login branding guide](../../apps/infra/auth0/branding/README.md#runtime-contract) for the 2× login and invitation images. Preserve published image URLs.
- Copy [the favicon](boxlite-favicon.svg) to the [dashboard](../../apps/dashboard/public/icon.svg) and [CLI](../../src/cli/web/favicon.svg). The [artwork tests](../../apps/dashboard/src/assets/Logo.test.tsx) compare all three files.
- Export the light favicon to a transparent ICO at 16, 32 and 48 px. Keep the [dashboard](../../apps/dashboard/public/favicon.ico) and [CLI](../../src/cli/web/favicon.ico) copies identical.
- Both consoles declare `/favicon.ico` with `sizes="32x32"` before the adaptive SVG so older browsers have an explicit fallback.
