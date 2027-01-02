# Registration and onboarding entry

## User flow

An account that still needs setup stays outside the Console navigation until its
next destination is known. Fresh visits open hosted sign-in directly.

Back and Cancel return to the homepage. A sign-in failure shows the
[recovery card](../../README.md#sign-in-to-boxlite) with Scout above the heading and account actions.

Sign-out recovery, verification, account confirmation and organization selection share the header and left-aligned heading in `AccountEntryLayout`.
Registration uses a 560px outer container.
Registration retains its setup caption, Account setup label and another-account footer.
Session checks show the Console loader. Returning users
do not repeat registration consent. Existing accounts
enter Boxes; explicit resource links retain their destination and admit the Console
for later navigation within the same user and organization. Entry matching follows
the router's case-insensitive and trailing-slash semantics. An owner whose
organization has no Boxes enters Quickstart instead; the organization's Box count
decides, not browser storage.

The entry decision is scoped to user and organization. A newly mounted decision
waits for a fresh read, including when cached data exists. After admission, changing
routes or refreshing data preserves the mounted Console shell. Read failures offer
retry without repeating successful registration. The gate performs read-only checks;
it does not confer API authorization or change membership.

## Local preview

From `apps`, run `yarn start:mock --port=4317`, then open
`http://localhost:4317/docs/onboarding-entry/preview.html`.
The harness renders production components with MSW account data and Cloudflare's
[official always-pass test key](https://developers.cloudflare.com/turnstile/troubleshooting/testing/).
The widget's red test notice is expected. No real account or resource is created.
Auth0 and production Siteverify were not exercised by this preview.

Use `?scenario=confirm` for a delayed account confirmation after clicking Create
account, or `?scenario=prepare` for a delayed organization read. `?scenario=error`
shows one failed organization read that Try again recovers.

`?scenario=welcome` opens the retired `/dashboard/welcome` link, which redirects to
Quickstart. Reopen the preview URL to restart; refreshing a redirected Dashboard URL
opens the regular mock console instead.

## Screenshots

Captured from the local browser at 1280×800, except the 390×844 mobile view.
The before view uses main at `666d436a5`; all other views use this change.

| Before verification                             | After verification                             |
| ----------------------------------------------- | ---------------------------------------------- |
| ![Before verification](before-verification.png) | ![Verification, light](verification-light.png) |

| Verification, dark                           | Confirmation                                  |
| -------------------------------------------- | --------------------------------------------- |
| ![Verification, dark](verification-dark.png) | ![Confirming account](confirming-account.png) |

| Preparation                                           | Recoverable error                                   |
| ----------------------------------------------------- | --------------------------------------------------- |
| ![Preparing organization](preparing-organization.png) | ![Organization read failed](organization-error.png) |

![Mobile verification](verification-mobile.png)

## Verification and boundaries

The pending/error shell assertions fail against the fully restored main production
code and pass with this change. Cached true and false decisions also require fresh
reads. Tests cover explicit links, non-owners, retries, and navigation continuity.
Run `make test:apps:dashboard` and `make build:apps:dashboard` from the repository root.

Cross-browser completion persistence, organization rename partial-success recovery,
and the remaining field-validation improvements are separate follow-ups. A saved
use case is not treated as proof that every onboarding step is complete.

The login organization chooser uses the compact account entry shell and the same `OrganizationChoices` rows as the Dashboard organization switcher. Both show organization name, full ID and default marker with identical row density and feedback; the entry header retains the signed-in email. In local mock previews, the Preview marker sits above the email row at phone widths so both remain legible without changing the setup header.

The sign-in error card is centered in the viewport. Registration remains top-aligned. Short viewports can scroll naturally.
