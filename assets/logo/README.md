## TL;DR

Use the glass cube for display, the simpler SVGs for dashboard controls and the frameless cube for browser tabs.

## BoxLite logo

The outer cube represents the host. The cyan cube inside it represents a Box. Its upright eyes give Scout a face.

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

- For large placements, use the glass logo. The rear edges fade before reaching Scout, and a cyan reflection separates the cube from the floor.
- For headers, use the [dashboard artwork](../../apps/dashboard/src/assets/Logo.tsx). Its padded wordmark keeps the symbol in place when the sidebar hides the text.
- For tabs, use the [theme-aware favicon](boxlite-favicon.svg). The inner outline and both eyes remain visible at 16 px.

The full mark uses a 1 px frame and a 1.5 px inner outline. The frame is gray on white.
The wordmark and eyes use deep cyan `#003A53` on light surfaces and cyan `#00B0F2` on dark surfaces.

## Updating exports

Keep SVG strokes non-scaling. Export rasters for their actual display size because shrinking a PNG shrinks the frame too.

1. Check both [README banners](../../.github/assets/) at 560 px wide and both sidebar crops in the [dashboard comparison](../../apps/dashboard/review-assets/scout.png).
2. Keep the dashboard and CLI favicons in sync with the adaptive SVG. Serve the ICO fallback at `/favicon.ico`. Listing it beside the SVG can make Chrome select the same fixed color in both themes.
3. Follow the [login branding guide](../../apps/infra/auth0/branding/README.md#runtime-contract) for hash-named files. Preserve URLs in existing invitations.
