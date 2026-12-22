## TL;DR

Publish content-hashed Auth0 branding assets with the dashboard before applying the reviewed tenant branding.

# Auth0 Universal Login assets

[Infrastructure index](../../README.md) · [Identity operations](../../docs/identity-and-mail.md)

The browser loads Universal Login branding from the selected stage's dashboard
origin. Source files live in `apps/dashboard/public/auth0/`; Vite copies them
into the dashboard build and Nest serves them through the stack domain.

Use Scout with the BoxLite name for invitations and authentication.
Keep previously published files so existing links work. Exclude unpublished drafts from the public directory.

| Public file                            | Source                                                                  | SHA-256                                                            |
| -------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------ |
| `boxlite-light-160fe74b.png`           | [Login widget](../../../../assets/logo/sources/login.svg), 608×192 px | `160fe74b24a912007962daaa31079a2f32af1d4425a50ef1b26c28373bc3576a` |
| `boxlite-link-9100f302.png`            | [Account link Form](../../../../assets/logo/sources/account-link.svg), 230×72 px | `9100f3022e150b75abd0f5803cf373fd5c728d705a341c9903d918aba35ce83d` |
| `boxlite-light-e912d3c8.png`           | Retained for previously published URLs                                  | `e912d3c8c795ff341e94906af378b395f3c4bfd35e8e0259732374c8cff47100` |
| `boxlite-black-c4762aa9.png`           | [Invitation and tenant](../../../../assets/logo/sources/invitation.svg), 206×64 px | `c4762aa9541b9d32c69be3de58be5108ee6ba2fe0bd0827f48326040be37f609` |
| `boxlite-black-3f7875da.png`           | Retained for previously published URLs                                  | `3f7875daa9a48723b208f68ac5bc59ed3d98c8d018443207ba16784ad5ccb656` |
| `manrope-8c2def02.woff2`               | [Console variable font](../../../dashboard/public/fonts/Manrope.woff2)  | `8c2def024c1bf31aacf3624ae3c4d701269b4ec3dc765c04830839f0d36b2d9e` |
| `Manrope-OFL-d6a309fc.txt`             | [Manrope license](../../../dashboard/public/fonts/Manrope-OFL.txt)      | `d6a309fcfb963d329a93baf9df66fa5f3c23a4be2b5f67edf24d6cafecde12ac` |
| `ibm-plex-mono-400-ba204497.woff2`     | `@ibm/plex-mono@2.5.0` `fonts/complete/woff2/IBMPlexMono-Regular.woff2` | `ba204497f16b6d334cee9d1e963a831b73e3a56e1d6300a8489d18df7214b350` |
| `IBM-Plex-OFL-d741e57d.txt`            | `@ibm/plex-mono@2.5.0` `LICENSE.txt` (normalized text)                  | `d741e57d5f865e294df801f96b7b5161a88b211df65887e4358d271c9fc5fb4f` |
| `github-invertocat-white-ccd84c89.svg` | `brand.github.com` `GitHub_Logos.zip` `SVG/GitHub_Invertocat_White.svg` | `ccd84c89b1056345608fc3489357f8acc7397e49a3cdc2d418b6c8016911d47b` |

IBM Plex Mono is published under OFL-1.1 by <https://github.com/IBM/plex>.
Keep the license beside the fonts.

The Invertocat is GitHub's trademark. The [brand toolkit](https://brand.github.com/foundations/logo)
permits a GitHub logo used to link to GitHub. The white variant keeps the
“Continue with GitHub” icon visible on the dark card.

Auth0's built-in SVG has a fixed near-black fill. Manage the icon through the connection's
`options.icon_url` separately from theme updates.

The [logo exporter](../../../../assets/logo/README.md#updating-exports) renders each lockup at 2×.
The dark widget displays the glass artwork from `branding/theme.json` at 72 px (`widget.logo_url`).
The 36 px account link Form uses a dedicated flat lockup with cyan lettering.

Consent screens, MFA and emails use the deep cyan lockup from `branding/tenant.json`
(`picture_url`, `PATCH tenants/settings`). The `black` filename prefix identifies
the light-background asset. Invitations display it at 32 px.

## Runtime contract

Universal Login uses the Console's default dark palette. The hosted page runs
on a different origin and cannot read the user's saved Console preference.

In [theme.json](theme.json), color names beginning with `--` refer to
`.dark` declarations in the [Console stylesheet](../../../dashboard/src/index.css).
Use literal HSL channels or six-digit hex values. A missing role, alias or
unsupported expression stops the sync.

The [Forms stylesheet](forms.css) uses the same theme colors and font for
verification and account linking. For example, `--primary` supplies the theme's
`primary_button` and the Form rule `var(--bl-primary_button)`.

The release command resolves these references before sending CSS. Keep the rendered CSS,
including the font face and ownership comment, within 5,000 characters.

`branding/theme.json` and `branding/tenant.json` contain stage-relative
`/auth0/*` paths. The Universal Login command resolves only those known fields
against the selected [target catalog](../targets.json) entry's `stackOrigin`; it does not substitute arbitrary
strings in the document. `branding/tenant.json` may declare `picture_url` and
nothing else, so this reconciler cannot collide with the rest of the tenant
settings that `bootstrap/auth0.ts` writes during provisioning.

Before reading Auth0 state, the command verifies the live stack identity and
GETs every asset with the public Auth0 origin. It requires HTTP 200, the
expected `image/png` or `font/woff2` media type, a nonempty bounded body, and a
compatible CORS header. For versioned files the first eight SHA-256 digits
must match the URL.

`apps/api/src/serve-static-cache.ts` gives `/auth0/` files:

```text
Cache-Control: public, max-age=31536000, immutable
Access-Control-Allow-Origin: *
X-Content-Type-Options: nosniff
```

When an asset changes, record its SHA-256 here and in the asset test. Keep the
first eight characters in the filename. Update each consumer and deploy the dashboard.

For theme and tenant references, run
`npm run auth0:universal-login -- preview --stage <name>`.

The [account link Form](../../bootstrap/account-link-form.ts) embeds the compact
logo and a stable Plex fallback. Changing either embedded URL changes the Form
definition that the login policy checks.

[Release branding](../../docs/identity-and-mail.md#release-branding)
checks the compact logo and sets the displayed font through Form CSS.
The manual Universal Login command checks the widget, tenant and font assets.

For a changed Form definition, follow the [account linking procedure](../../docs/identity-and-mail.md#account-linking-at-login)
with `--replace-link-form` during preview and apply.

## Dashboard rollback

Keep all published font and logo URLs available during rollback.
Auth0 retains its applied URLs, and sent invitations keep the URL embedded at send time.

- If the rollback drops the widget or tenant logo, first restore the previous `widget.logo_url` and `picture_url`. Check that the earlier images load, then [preview, apply and verify the branding](../../docs/identity-and-mail.md#universal-login-branding) for that stage.
- Before dropping the Form image, [restore the previous Form definition](../../docs/identity-and-mail.md#account-linking-at-login) and verify both the sign-in and account linking screens.
- Keep serving the original PNG bytes at every URL used in sent invitations, even after restoring Auth0. Check an earlier invitation against the rolled-back dashboard.
