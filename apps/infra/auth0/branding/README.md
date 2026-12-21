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
| `boxlite-light-c485e4f9.png`           | [Login widget](../../../../assets/logo/sources/login.svg), 608×192 px | `c485e4f986928cfc9a7189735676fdbebbb5fc7756e4769612ab0e22459eb52a` |
| `boxlite-link-624b304d.png`            | [Account link Form](../../../../assets/logo/sources/account-link.svg), 230×72 px | `624b304dff1a2038820ab209a23171b71bb58bd1703bff20099272b8f923b156` |
| `boxlite-light-e912d3c8.png`           | Retained for previously published URLs                                  | `e912d3c8c795ff341e94906af378b395f3c4bfd35e8e0259732374c8cff47100` |
| `boxlite-black-520837fe.png`           | [Invitation and tenant](../../../../assets/logo/sources/invitation.svg), 206×64 px | `520837fea1d56cc2f157336d2f9ad445bc28eb9b24cc09ddbccef10dc8d75030` |
| `boxlite-black-3f7875da.png`           | Retained for previously published URLs                                  | `3f7875daa9a48723b208f68ac5bc59ed3d98c8d018443207ba16784ad5ccb656` |
| `ibm-plex-mono-400-ba204497.woff2`     | `@ibm/plex-mono@2.5.0` `fonts/complete/woff2/IBMPlexMono-Regular.woff2` | `ba204497f16b6d334cee9d1e963a831b73e3a56e1d6300a8489d18df7214b350` |
| `IBM-Plex-OFL-d741e57d.txt`            | `@ibm/plex-mono@2.5.0` `LICENSE.txt` (normalized text)                  | `d741e57d5f865e294df801f96b7b5161a88b211df65887e4358d271c9fc5fb4f` |
| `github-invertocat-white-ccd84c89.svg` | `brand.github.com` `GitHub_Logos.zip` `SVG/GitHub_Invertocat_White.svg` | `ccd84c89b1056345608fc3489357f8acc7397e49a3cdc2d418b6c8016911d47b` |

IBM Plex Mono is published under OFL-1.1 by <https://github.com/IBM/plex>.
Keep the license beside the fonts.

The Invertocat is GitHub's trademark rather than an OSS asset: the brand toolkit
at <https://brand.github.com/foundations/logo> permits a GitHub logo used to link
to GitHub, which is what a "Continue with GitHub" button does. The white variant
is here because Auth0's built-in social icon is the near-black `#161514` mark on
the widget's `#1A1D24` background, and no theme token recolors it — the SVG it
inlines carries a literal fill, not `currentColor`. This one file is wired
through the connection's `options.icon_url` instead of `branding/theme.json`, so
the Universal Login command neither reads nor writes it.

The [logo exporter](../../../../assets/logo/README.md#updating-exports) renders each lockup at 2×.
The 96 px dark widget uses glass artwork from `branding/theme.json` (`widget.logo_url`).
The 36 px account link Form uses a dedicated flat lockup with cyan lettering.

Consent screens, MFA and emails use the deep cyan lockup from `branding/tenant.json`
(`picture_url`, `PATCH tenants/settings`). The `black` filename prefix identifies
the light-background asset. Invitations display it at 32 px.

## Runtime contract

`branding/theme.json` and `branding/tenant.json` contain stage-relative
`/auth0/*` paths. The Universal Login command resolves only those known fields
against the selected [target catalog](../targets.json) entry's `stackOrigin`; it does not substitute arbitrary
strings in the document. `branding/tenant.json` may declare `picture_url` and
nothing else, so this reconciler cannot collide with the rest of the tenant
settings that `bootstrap/auth0.ts` writes during provisioning.

Before reading Auth0 state, the command verifies the live stack identity and
GETs every asset with the public Auth0 origin. It requires HTTP 200, the
expected `image/png` or `font/woff2` media type, a nonempty bounded body, and a
compatible CORS header.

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

The [account link Form](../../bootstrap/account-link-form.ts) embeds the theme font and its own logo URL.
Verify that the stage serves the Form PNG and that its hash matches this table.
Universal Login checks the widget, tenant and font assets only.

For a changed Form, follow the [account linking procedure](../../docs/identity-and-mail.md#account-linking-at-login)
with `--replace-link-form` during preview and apply.

## Dashboard rollback

Keep all published logo URLs available during rollback.
Auth0 retains its applied URLs, and sent invitations keep the URL embedded at send time.

- If the rollback drops the widget or tenant logo, first restore the previous `widget.logo_url` and `picture_url`. Check that the earlier images load, then [preview, apply and verify the branding](../../docs/identity-and-mail.md#universal-login-branding) for that stage.
- Before dropping the Form image, [restore the previous Form definition](../../docs/identity-and-mail.md#account-linking-at-login) and verify both the sign-in and account linking screens.
- Keep serving the original PNG bytes at every URL used in sent invitations, even after restoring Auth0. Check an earlier invitation against the rolled-back dashboard.
