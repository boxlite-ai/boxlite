## TL;DR

Publish content-hashed Auth0 branding assets with the dashboard before applying the reviewed tenant branding.

# Auth0 Universal Login assets

[Infrastructure index](../../README.md) · [Identity operations](../../docs/identity-and-mail.md)

The browser loads Universal Login branding from the selected stage's dashboard
origin. Source files live in `apps/dashboard/public/auth0/`; Vite copies them
into the dashboard build and Nest serves them through the stack domain.

Use the compact Scout symbol for sign-in and the full name on invitations.
Keep previously published files so existing links work. Exclude unpublished drafts from the public directory.

| Public file                            | Source                                                                  | SHA-256                                                            |
| -------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------ |
| `scout-774b20cf.png` | [Dark Scout](../../../../assets/logo/boxlite-symbol-dark.png), 192×192 px | `774b20cf6ccde06ee10da9f3ecfb40811f9b0905ad195aed59a9ea279c49a371` |
| `boxlite-light-160fe74b.png`           | [Retained login lockup](../../../../assets/logo/sources/login.svg), 608×192 px | `160fe74b24a912007962daaa31079a2f32af1d4425a50ef1b26c28373bc3576a` |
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
The dev widget displays the 4× Scout symbol at 48 px.
The 36 px account link Form uses a dedicated flat lockup with cyan lettering.

Keep the deep cyan fallback for light consent, MFA and email surfaces in `branding/tenant.json`
(`picture_url`, `PATCH tenants/settings`). The `black` filename prefix identifies
the light-background asset. Invitations display it at 32 px.

## Production page layout

The [BoxLite page](page.html) places Auth0's widget between the Scout header
and legal links. The [Liquid template](https://auth0.com/docs/customize/login-pages/universal-login/customize-templates)
uses Auth0's head and widget tags without the automatic layout class. Auth0
still renders the credential controls, validation messages and challenges.

Keep custom scripts, credential inputs and generated Auth0 class names out of the template.
At 900 px the illustration disappears and the form fills one column.
Tall prompts scroll vertically.

Check at 320 px when changing the spacing around the widget. Verify that a keyboard
user can reach the last link and that right-to-left prompts keep their direction.

The [renderer](../page-template.ts) accepts hex colors from the resolved
theme and stamps the result. It uses system sans for the prompt when the
published font is Plex Mono.

Production hides the duplicate widget logo.
Dev uses the native layout and the same email-first theme. Follow the
[enrollment procedure](../../docs/identity-and-mail.md#enroll-the-production-page-template)
before the first production branding update.

## Screen coverage

The default theme supplies the widget, page, controls, labels, icons, links,
focus, hover, read-only, success and error colors across Universal Login.
The dark CAPTCHA preference applies where supported. A new native prompt
inherits the theme without a new CSS selector.

The [Auth0 text catalog](https://auth0.com/docs/customize/login-pages/universal-login/customize-text-elements#prompt-values)
lists 81 screens in 36 families at review time. The separate
[rendering API](https://auth0.com/docs/api/management/v2/prompts/patch-rendering)
lists 92 screen names across 37 prompt values. Use the text checklist below
alongside the enabled screens in the tenant.

| Journey | Native prompt families | Screens |
| --- | --- | ---: |
| Sign-in and sign-out | login, login-id, login-password, login-passwordless, login-email-verification, logout | 8 |
| Create an account | signup, signup-id, signup-password | 3 |
| Verify identity | email-identifier-challenge, email-otp-challenge, email-verification, phone-identifier-challenge, phone-identifier-enrollment | 5 |
| Recovery | reset-password, including status, errors and MFA challenges | 14 |
| MFA | mfa, mfa-email, mfa-otp, mfa-phone, mfa-push, mfa-recovery-code, mfa-sms, mfa-voice, mfa-webauthn | 31 |
| Passkeys | passkey-enrollment, passkey-enrollment-local | 2 |
| Device and approval | device-flow, async-approval-flow, consent | 8 |
| Organization | organizations, invitation | 3 |
| Protection, tickets and status | brute-force-protection, captcha, common, status | 6 |
| Hosted Form frame | custom-form | 1 |

The [Management API](https://auth0.com/docs/api/management/v2/prompts/put-custom-text-by-language)
also names `confirmation`, `customized-consent` and `passkeys`. Check enabled
variants in the tenant preview. Keep native translations and security messages
unless a [managed English field](prompts/en) replaces them.

| Separate surface | Styling and review |
| --- | --- |
| [Console entry](../../../dashboard/src/pages/LandingPage.tsx) | Direct sign-in, registration consent, homepage on Back or Cancel, error retry and account switching |
| [Verification](../../bootstrap/auth0/email-verification-form.json) | Form CSS for the address, code, errors, resend and cooldown |
| [Account linking](../../bootstrap/auth0/account-link-form.json) | Form CSS for read-only email, password, code handoff, cancel, error and focus |
| [Tenant error](../../../dashboard/auth-error.html) | Script-free recovery document with no query reflection. Set its URL during [setup](../../docs/identity-and-mail.md#set-up-each-environment-once) |
| [CLI callback](../../../../src/cli/web/auth-return.html) | Offline terminal guidance for both outcomes, packaged in the CLI |

Verify signup, recovery, OTP delivery, MFA enrollment and account linking
with disposable identities on dev. `make test:apps:dashboard:auth0` renders
the Form graphs locally and exercises an intercepted browser flow. The protected workflow’s
browser checks the actual sign-in and signup prompts and a returning dev session.

Identity providers control their own pages. Browsers and operating systems
control passkey dialogs. Auth0 email templates use the separate
[mail procedure](../../docs/identity-and-mail.md#outbound-mail).

## Runtime contract

Universal Login uses the Console's default dark palette. The hosted page runs
on a different origin and cannot read the user's saved Console preference.

In [theme.json](theme.json), color names beginning with `--` refer to
`.dark` declarations in the [Console stylesheet](../../../dashboard/src/index.css).
Use HSL channels, six-digit hex or a direct CSS variable reference. Missing
roles, cyclic references and unsupported expressions stop the sync.

[Console sizes](../../../dashboard/console-theme.json) drive Tailwind and the hosted type
scale. Auth0 accepts up to 150% for titles. The generator chooses a reference
size large enough to represent both body and heading text.

Use a content-hashed WOFF2 under `public/auth0/` for the first sans face and
keep the preload URL aligned. Older files must remain available for rollback.

| Console roles | Use | Minimum contrast |
| --- | --- | --- |
| card-foreground, muted-foreground, link, status colors | Headings, labels, links, feedback | 4.5 against the card |
| primary-foreground on primary | Main action | 4.5 |
| foreground on field-surface, muted-foreground on secondary | Entered and read-only values | 4.5 |
| border-hover, ring, icons | Control edges, keyboard focus and icons | 3 against adjacent surfaces |
| control, surface | Button and input corners, outer widget | 1–10 px and 0–50 px |


The [Forms stylesheet](forms.css) uses the same theme colors and font for
verification and account linking. For example, `--primary` supplies the theme's
`primary_button` and the Form rule `var(--bl-primary_button)`.

The branding workflow resolves these references before sending CSS. Keep the rendered CSS,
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
first eight characters in the filename.

Use a plain file path without a query or fragment.
Update each consumer and deploy the dashboard.

For the tenant image, run `npm run auth0:universal-login -- preview --stage <name>`.
For the enrolled theme, use [the workflow preview](../../docs/identity-and-mail.md#verify-and-recover).

The [account link Form](../../bootstrap/account-link-form.ts) embeds the compact
logo and a stable Plex fallback. Changing either embedded URL changes the Form
definition that the login policy checks.

[The branding workflow](../../docs/identity-and-mail.md#independent-branding-updates)
checks the compact logo and sets the displayed font through Form CSS.
The manual Universal Login command checks the widget, tenant and font assets.

For a changed Form definition, follow the [account linking procedure](../../docs/identity-and-mail.md#account-linking-at-login)
with `--replace-link-form` during preview and apply.

## Dashboard rollback

Before removing `/auth-error.html`, reset the tenant Custom Error Page URL or point it to a working page.
Keep all published font and logo URLs available during rollback.
Auth0 retains its applied URLs, and sent invitations keep the URL embedded at send time.

- If the rollback drops the widget or tenant logo, first restore the previous `widget.logo_url` and `picture_url`. Check that the earlier images load, then update [the tenant image](../../docs/identity-and-mail.md#universal-login-branding) and [the widget](../../docs/identity-and-mail.md#independent-branding-updates).
- Before dropping the Form image, [restore the previous Form definition](../../docs/identity-and-mail.md#account-linking-at-login) and verify both the sign-in and account linking screens.
- Keep serving the original PNG bytes at every URL used in sent invitations, even after restoring Auth0. Check an earlier invitation against the rolled-back dashboard.
