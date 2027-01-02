# BoxLite console

The web console at `app.boxlite.ai`. A Vite + React app, built and tested
through Nx as the `dashboard` project.

From `apps/`, `npm run start:dev` starts the local console at
`http://localhost:3000` and proxies `/api` to the dev control plane. An unset or
empty `VITE_BASE_API_URL` uses the current origin's `/api` prefix.

## Loading and retrying the dashboard

Use **Reload page** for script failures or **Try again** for missing or invalid sign-in settings.
If another attempt fails, keyboard focus stays on **Try again** unless you moved it.
Blocked storage limits theme changes to the current page.

Tab and Shift+Tab keep focused controls below the top bar and announcement banner.
Use the arrow keys to move between tabs, including when the list scrolls sideways.

Dialogs return focus to the opener when available. In **Auth settings**, Escape and **Close** return to the gear.
Settings stay open if the user list finishes loading and changes the default Auth section.

When a failed image pull opens the registry form on another page, dismissing it returns focus to **Connect a registry** there.
If the registry list reports that private registries are unavailable, focus moves to the explanation.

Press Alt+T to expand notifications, then Tab to reach earlier actions.

Repeated failures to load members share one notification per organization. A successful lookup clears it.
If the next lookup fails while the old notification is closing, the new error stays visible.

| While a request is pending | What happens next |
| --- | --- |
| Edit Variables, New Environment, a registry credential or New Box | A successful save confirms the submitted values and leaves newer edits open. Submit those edits separately. |
| Change a registry username while saving | Success clears the submitted password. A replacement password typed during the save stays in the form. |
| Save again after connecting a registry | The host and prefix stay editable. **Save changes** updates the login just created. A different host or prefix uses **Connect**. |
| Start typing a new secret while New Box runs | The secret draft stays open when the Box is created. The submitted Box only uses secrets selected at submission. |
| Change filters or leave and return to a rate-limited list | Audit, Apps and CI Runners each honor their own server wait for the current organization. |
| Press **Refresh** on a Box while Audit is rate limited | Repeated clicks queue one refresh for that audit view. It runs after the wait when the view is open. |

Switching environments clears the Variables editor. Switching organizations clears the registry form.
Reopening Variables shows which deployments are still saving, even if another save finished first.

An edited plain variable can replace its own confirmed value. If the list shows a competing change, use **Edit** on that row.

The default query policy skips automatic retries for HTTP 4xx errors. Regular polling is separate.
When a 429 supplies a positive delay in seconds, the affected list also pauses polling, refreshes and manual retries until that deadline.

**Webhooks → Test** uses the supplied delay or ten seconds after a 429. Send another test explicitly when the button becomes available.

Leaving Quickstart or closing New Box stops the redirect while creation continues.
Check Boxes before creating another Box.

## Finding and opening Boxes

Boxes opens in List view with the first Box selected at widths of 665px or more.
On phones, select a Box to show its actions below the list.

The action bar identifies the selected Box and shows its status, any failure reason and available actions.
It keeps the full table width and leaves pagination within reach. Browsing Boxes skips metrics, audit and secret requests.

On phones, long Box names wrap and the ID shares a row with the actions when they fit.
On short screens, scroll down to the action bar, then scroll inside it to reach controls below a long error message.

Open **Terminal** to expand the inspector below the list. The shell uses the full width and just over half the screen height, whether you open it from the bar, a row or a card.
On short screens, scroll up to browse the list or choose **Maximize terminal** for more room.

**Restore terminal** returns to the bottom inspector. **Close terminal** ends the session and keeps the same Box selected.

| Goal | Action |
| --- | --- |
| Find a Box | Press `/` and enter a name prefix or an exact UUID |
| Turn off the shortcut | Uncheck **Use / to search Boxes and Secrets** in the profile menu. This browser remembers your choice |
| Narrow the results | Choose one or more statuses in **Filter**. Starting includes image pulls and restores |
| Recover from zero matches | Choose **Clear filter** to clear both search and statuses |
| Inspect another Box | Select a row or card, or use the arrows to move through the current page |
| Clear the selection | Close details, press Escape outside the terminal or select the same row again |
| Open the full page | Choose **Open full page** or follow the selected Box name for [startup settings](#box-startup-settings), lifecycle, activity, SSH, network settings, [attached secrets](#attached-secrets) and mounted volumes |
| Work in a running Box | Choose **Terminal** in the action bar or use the shortcut in the list |
| Resume work | Choose **Start** or **Recover** when available |
| Stop, checkpoint or delete a Box | Open its actions menu |
| Get setup help | Choose **Quickstart** beside the Boxes heading or in the profile menu |

Both links open Overview in the same workspace.
The heading receives focus unless you have moved it elsewhere. Back returns to your filtered list and selection.

Overview slides in slightly from the right over 150 ms. Reduced motion, direct links, Back and Forward skip the animation.

Choose **Copy name** to copy a Box name without opening the Box.
Each successful copy keeps the check mark visible for 1.3 seconds, even when you copy the same name again.
Closing the view cancels its pending reset.

Copy the URL to share your view with a teammate in the same organization.
The link includes the search text, statuses, sort, page, page size and layout.
It restores the selected Box without starting a shell.

The initial desktop selection stays local until you choose a Box or change the list.
The `box` parameter identifies the shared selection.

Back retraces selections and list changes. Typing updates the current history entry.

Changing the filters returns to page one. Removing the last status keeps any active search.
Clear both search and status to see new Boxes automatically on the first page with the default sort when a creation event arrives.

The panel follows its Box through reordering.
If a successful response omits the selected Box, the panel closes and lost keyboard focus returns to search.

If Back restores a Box missing from a cached page, the dashboard checks the server once before clearing the selection.
An offline retry keeps the selection until the request finishes.
While results are pending or a request has failed, the list and panel actions stay disabled, including **Delete** in an open confirmation dialog.

An open actions menu and the current terminal stay open during a refresh.
You can still copy the Box ID, open the full page, close the terminal or close the panel.

After a refresh, keyboard focus returns to the same list or panel control if it’s still available.
For example, **Next Box** and **Stop** regain focus only if the panel still shows the same Box and the button is enabled.
Moving focus elsewhere cancels that return, even if you then leave the new control.

If loading the list or looking up an exact UUID fails, choose **Retry** above the list and panel.
A missing UUID still shows any Boxes whose names start with the search text.

| Data | Availability |
| --- | --- |
| Name, status and last event | Sort across all matching pages |
| Allocated CPU and memory | Sort when all matches fit on one page |
| Usage | Overview shows the last hour of CPU and memory utilization for a running Box when both measurements are available |
| Allocated resources | Overview shows provisioned CPU, memory and disk even when measurements are missing |
| Audit | The full Box page shows event history to members with audit access |

Switching Boxes also ends the shell session.

Use **Maximize terminal** for more space in the same session.
Use the terminal link’s browser menu to open a dedicated terminal in a separate tab.

A fresh organization count of zero opens Quickstart.
Paging appears for multiple pages and stays available when you choose a custom page size.

Compare the [original inventory](review-assets/box-filters/before.png) with [cards](review-assets/box-filters/after.png), [list](review-assets/box-filters/list.png), [dark](review-assets/box-filters/dark.png) and [mobile](review-assets/box-filters/mobile.png) using synthetic data.

To check keyboard focus, tab to **Next Box** and wait for a refresh.
Compare the [missing focus ring](review-assets/inspector-focus/before.png) with the [restored focus ring](review-assets/inspector-focus/after.png).

### Reading Box metrics

Choose **Open full page → Metrics** to compare CPU, Memory, Network and Disk.
Each chart appears when it has readings. On short screens, scroll the page to reach each chart.

The default range covers the last hour. Select a range from **15m** to **7d**, or choose **Refresh metrics** to advance it immediately.

| Chart | How to read it |
| --- | --- |
| CPU | The latest percentage appears beside the average and peak. The dashed peak trace appears for **24h** and **7d**. |
| Memory and Disk | Switch each chart between **%** and **GiB** independently. In GiB, the dashed line shows the memory limit or total disk space. |
| Network | The solid line shows downloads to the Box. The dashed line shows uploads from the Box. |

When only peaks are available for a resource, the page shows **CPU peak** in percent or **Memory peak** in GiB.
The headline is the highest peak in the selected range. Hover to read each sample.

A dot marks an isolated peak, and gaps stay open. If the response contains only capacity limits, the page shows **No metrics available**.

See [Box metric history](../infra/docs/clickhouse.md#box-metric-history-contract) for sampling intervals, aggregation and gaps.

## Production dashboard checks

With Google Chrome installed, run the [live checks](../../.github/workflows/README.md#production-dashboard-checks) from the repository root.

```sh
make test:apps:dashboard:live
make test:apps:dashboard:live DEVICE=mobile
```

The first command checks both mobile and desktop. The second isolates mobile. Each device replaces its directory under `target/dashboard-production/`.

An anonymous browser opens `/dashboard/boxes` and follows the **Continue to BoxLite** prompt when present.
It checks for an authorization request to `auth.boxlite.ai` and closes without entering credentials or saving the login journey.

Three fresh Chrome sessions then open `https://app.boxlite.ai/ci/dashboard-shell`.
This intentionally unmatched path loads the production bundle and configuration without redirecting to hosted sign-in.

The server must serve the app successfully. The Console must render its **404** heading and **Go to Dashboard** button at that address.
Each run must provide every metric for the requested device.

Inspect the HTML and JSON reports for individual runs and `summary.json` for the medians and budget warnings.
These checks cover public entry only. They cannot verify authenticated access to Boxes.

The `landmark-one-main` warning points to the [page-not-found screen](src/pages/NotFound.tsx), which lacks a main landmark.

## Dashboard quality checks

Install Chromium once with `(cd apps && yarn playwright-core install --no-shell chromium)`.
From the repository root, run the same two browser checks as [Dashboard Tests](../../.github/workflows/README.md#dashboard-browser-checks).

| Command | What it checks |
| --- | --- |
| `make test:apps:dashboard:quality` | Signed-in journeys, accessibility and Lighthouse on a mock workspace. Keep loopback port 4173 free. |
| `make test:apps:dashboard:production` | Production packaging and the sign-in request from a fresh browser. No account or credentials required. |

The production check uses the [API image's build settings](../api/Dockerfile) and writes to `apps/dist/dashboard-production`.
This keeps the configured bundle in `apps/dist/apps/dashboard` intact while a local API serves it.

The check rejects the mock worker and follows **Return to BoxLite** from the error page.

```text
/auth-error.html → Console → /%BOXLITE_BASE_API_URL%/config → test provider → authorization request
```

The placeholder stays in the bundle until the API starts.
Playwright intercepts configuration and identity provider traffic to verify the client ID and return address without a live login.

### Mock workspace

Vite builds the mock Console in `apps/dist/dashboard-quality`. The mock worker starts before the first API request.

Playwright checks both themes at 375px and 1280px. It tests search, empty results, recovery, layout switching, status filters, reload, Back and automated accessibility.
It checks that selecting Boxes skips detail requests and tests terminal sizing, attached secrets, volume access, metrics and audit history.

The [inspector focus checks](scripts/tests/box-focus.mjs) delay mock replies while the dashboard polls normally.
They track the original **Start** button because a poll can replace it before Playwright checks whether it disappeared.

| Before the poll | While the list reply is pending | After the reply |
| --- | --- | --- |
| Focus **Terminal** | Chromium blurs the disabled button | Focus returns to that exact button |
| Focus **Terminal** | Visit search and leave it | Focus stays off **Terminal** |
| Focus **Next Box** on **batch-worker** | Go Back to **web-api**, then Forward to **batch-worker** | Focus stays on the page body even though the same button is available |
| Start **batch-worker** | Keep the start request pending | **Start** stays disabled and does not reclaim focus when the operation finishes |
| Start **batch-worker** and focus **Next Box** | Keep the start request pending | **Next Box** regains focus and keeps it when the operation finishes |
| Start **batch-worker** and focus **Next Box** | Finish Start first and verify the inspector stays locked | **Next Box** regains focus and **Start** becomes available |

At 360px tall, Playwright checks scrolling, reopening after reload and resizing across 1024px.
It also checks Escape, focus return and accessibility in the open drawer at 375px and 1023px wide.

At 375px, it waits for populated Checkpoints, Images, registries, image details, Quickstart, Applet, members and invitations before running axe.

At 320px, it checks both Audit views, Applet details, provider sign-in, billing usage and history, and the profile menu.
At 320px and 1280px, it checks that member details fit and that you can reach Referrals and all four Privacy switches.

At the same width, it checks sign-in failures, account-switch failures and the static sign-in error page.
The error page must ignore query text, load without scripts and expose a keyboard-accessible return link.

Run `make test:apps:dashboard:auth0` to check the [production layout](../infra/auth0/branding/README.md#production-page-layout)
with tall, narrow and right-to-left prompts, the styled Forms and a login flow with intercepted browser traffic.
The [branding workflow](../infra/docs/identity-and-mail.md#independent-branding-updates) checks the deployed identity provider.

Check the public frame before access, then verify the selected tabs, keyboard scrolling and action names against the rendered page.
[Dashboard Tests](../../.github/workflows/README.md#dashboard-browser-checks) also enforces Lighthouse budgets.

The Linux runner provides 64 MiB of shared memory at `/dev/shm`.
Lighthouse launches Chrome with `--disable-dev-shm-usage` to use temporary files for shared memory on Linux.

Each mock run replaces `target/dashboard-quality`. Check the screenshots, axe reports and the five Lighthouse reports for each device.

These lab checks use a returning mock user. They cannot establish live authentication, API latency or complete accessibility.

### Console startup

The browser can download the public frame while the bootstrap script clears the GitHub callback URL.
Only then can the frame run. Its static dependencies stay separate from the application and optional routes.

```text
HTML ─┬─ bootstrap → clear callback ─┐
      └─ preload frame ─────────────┴─ render public frame ─┬─ read public configuration ─┐
                                                          └─ load application ─────────┴─ check access → Boxes
```

On a cold visit to `/dashboard/boxes` in production, check the Network panel.
The frame should download once and the configuration request should start before the main script finishes.

The configuration provider shares a pending request or a successful result.
If the early request exhausts its retries before the application loads, the provider starts a fresh request.

Registration can refresh the configuration.
Mock builds wait for the service worker before requesting configuration.

For a signed-in visit, measure the first visible Box name separately from the public frame.

```text
configuration → sign-in → registration check → organizations → selection → inventory → first visible Box name
```

Configuration and organizations render the same public frame while their queries are pending.
Suspending either read can delay the next request until React retries the render, even after a fast response.

Scope the organization query to both the account and the mounted provider.
Returning to the same account starts a fresh read even if the previous client still has a request in flight.

An empty list opens organization setup. A failed initial read goes to the error boundary.
Ignore errors from a previous visit.

Only the latest list refresh can update the list and its saved selection.
Track organization switches separately so a background refresh cannot cancel a switch.
Only the latest switch can save the active session and notify listeners.

A deployment replaces the page files, so an open tab can ask for a file that is gone. The server answers `404` for a missing file under `/assets/`.

```text
page file missing → ask the server for its build ─┬─ another build → reload once → page opens
                                                  └─ same build, no answer or already tried → error dialog
```

`src/lib/stale-build.ts` compares the start-up scripts named in `index.html`. Each change of build reloads a tab once, so two servers with different builds cannot cause a loop.

Catch the error of an optional file where it is used, as the code highlighting does. An uncaught one reloads the page.

To investigate a slow first row, compare the end of each response with the start of the next request in the Network panel.
In the fleet preview, also check the `boxlite-fleet-ready` mark. It tracks the named fixture `worker-4` with no open dialog.

Keep the bootstrap group first in [Vite](vite.config.mts). Rolldown assigns shared dependencies to the first matching group.
Keep application helpers out of bootstrap so URL cleanup runs independently.

Keep the [sign-in history checks](src/lib/sign-in-history.ts) free of imports so the public frame can check Back without loading the sign-in library.

The browser checks allow 25 startup scripts before interaction.
The static sign-in error page must work without any scripts or module preloads.
Returning from hosted sign-in with Back skips the configuration read and goes home.

Compare the five Lighthouse reports per device, including the `boxlite-fleet-ready` mark for populated rows.
That mark records browser time in the trace.
Lighthouse simulates paint times separately.

## Create Box sizing

New Box offers six presets from 0.125 to 4 vCPU. The default is 1 vCPU, 1 GiB
of RAM and 10 GiB of disk. Sub-core presets pair CPU and memory at 1:2
(0.125/0.25, 0.25/0.5, 0.5/1), with 10 GiB of disk.

Preset names identify configurations and carry no workload guarantees.
Each card shows the resources available under the organization's limits and the
hourly estimate from the usage-price query when rates are available.
A check mark identifies the selected size, and **Adjusted** indicates an organization limit.

**Larger or custom box** opens the inline resource editor, scrolls it into view,
and focuses CPU. It retains three-decimal CPU input. Its +/- controls move between 0.125, 0.25,
0.5, 1, 2, 4, 8 and 16 vCPU, respecting a lower organization ceiling.

Correct invalid fields inline. Disk requires whole GiB above zero. For example, `1.5` stays editable and blocks creation.

Retry failed image or volume lookups in the picker. An empty list means no matches.

The footer shows the total beside **Create Box** and keeps missing rates distinct from free usage.
**Price breakdown** shows the estimated costs of CPU, memory and disk for the current
configuration. Scroll the panel with the arrow keys and press Escape to return to the button.

A valid Custom draft survives preset comparisons within the open dialog and is
clamped to current limits when restored. Closing or changing organization clears
that saved draft. Creation still uses the existing REST mutation and server validation.

**Browse images** is the visible catalog action beside the editable image reference.
The Image suggestions menu tracks the entire input's width, including after dialog
resizing. Long references wrap within the menu; an overflowing selected reference is
also shown in full below the editable input. Neither presentation changes the image
reference sent to the API.

Volumes and Lifecycle are directly visible sections, without an Advanced disclosure.
Their existing defaults, validation and submission behavior are unchanged.

## Subscription value when creating a Box

The price footer compares the selected CPU, memory and disk configuration with
subscription included usage. The published **PAYG estimate** stays primary for all
users, including subscribers. A muted supplementary line expresses the percentage
lower effective hourly cost within included usage (90% for Starter when the full $100 allowance is used).
The summary says "with a subscription", without implying the benefit is exclusive
to Starter. Price breakdown keeps a concise allowance assumption and PAYG overage explanation,
without repeating plan-specific monthly pricing or an effective dollar estimate.
The ratio is the catalog monthly price divided by included usage value, shared with
Billing Plans; it never uses the wallet purchase multiplier.

The price breakdown retains published per-resource consumption and explains that
the estimate assumes the full monthly allowance is used. It is not an invoice or
historical paid-price calculation. Remaining quota is consumed at published rates;
ordinary wallet funding uses those same rates after quota is exhausted.
Trials, expired cycles, unmatched/custom plans, quota mismatches and read errors do
not produce a paid-benefit claim. Converted trials and scheduled cancellations
retain paid benefits while otherwise eligible. Organization placeholder data is ignored.

PAYG recommendations use the same documented numeric Box limits as the Billing
benefits table. Unknown tiers or configurations beyond those limits do not get a
plan-specific quote. View plans opens a separate tab, preserving the mounted create
draft without storing environment variables or triggering payment or creation.

## App hosting

See the [UI walkthrough and screenshots](app-hosting-ui.md) for the current mock experience.

Every organization sees **Applications → Applet**. The App list and the early access
page both use **Applet** as their title. If the organization lacks `read:apps`,
both the menu and direct App links open the early access page.
Select **Get early access** to ask the BoxLite team to contact you at your
account email. Backoffice grants access separately.

Members with effective `read:apps` go directly to the App list or the linked App
and environment. In an invited organization, members who lack App read permission
see a prompt to contact their organization administrator.
Creating and editing Apps requires effective `write:apps`. Deleting an entire
App requires effective `delete:apps`. API key creation offers the App scopes
enabled for the organization that the current member can grant.

In mock mode, `/dashboard/apps?appHosting=enabled` opens the sample Apps list
directly. Use `?appHosting=restricted` to try the early access request. With
`VITE_MOCK_MULTIPLE_ORGANIZATIONS=true`, select **Research Collective** to try
the request flow for an uninvited organization.

App hosting uses shared resource headings, buttons and type sizes. Manrope falls back to Inter, with Commit Mono for technical values.

Cards open the app detail page. Open-app and menu actions work independently. Platform addresses use generated environment identifiers, including in mock data.

App detail pages use a 16px spacing rhythm and keyboard-accessible segmented tabs. Tab wrappers add no extra vertical margins.

Undeployed apps show an outline Box and draft window. Deployed apps show a cloud illustration until screenshots load or if the request fails.
Illustrations fill the central 64% of the preview, while screenshots fill the available area.

The early access page illustrates idea → code → hosted app over 4.8 seconds and lists compatible coding agents.
Reduced motion disables this entrance sequence. Card placeholders stay static.

**Applet** appears immediately after CI in Applications. It uses the same OIDC session,
organization switcher and resource permissions. Its management requests go to
`/api/v1/{organizationId}/apps` through the shared `ApiClient`; the App detail
projection is `GET /apps/{appId}/view` within that organization namespace.
Deployments, environments, services, authentication, database, volumes,
variables and logs remain within the selected organization and environment.

The Apps list, App details and environment list show the URL after the environment's
first healthy deployment. The BoxLite preview URL uses none of the organization's
platform-domain allowance. To attach a name the organization holds, open the
environment's **Domains** tab and choose **Bind domain**.

Deleting an active App moves it to **Recently deleted** for seven days. Choose
**Restore** to bring it back, or **Delete** beside Restore to remove it permanently
before the retention period ends. Enter the App name to confirm. Permanent deletion
removes the App's Boxes, volumes, database project and stored source. Its name
becomes available again when cleanup finishes.

The App overview gives your coding agent the organization URL, App name and
environment. Install the [BoxLite CLI](../../docs/reference/cli/README.md#installation--verification). Run the `boxlite auth login` command in the
instructions to sign in with your account or an organization key. Then run
`boxlite app init --app <name> --env <environment>` in the project directory.
To create an organization key for deployments, open **API Keys → New API key →
Adjust permissions** and select Apps read and write access.

App query keys include the organization. Switching organizations resets open
forms and takes the user back from App details to the App list.
Mutations retain their originating organization and environment, so a late
response refreshes only that scope. Source archives, exports and previews use
the platform bearer, and opening a private App uses a one-time browser ticket.
No separate console login, cookie client or production mock backend is required.

## New-account registration

Fresh visits start hosted sign-in directly, including when `/api/config` publishes
`legal`. The registration form shows the Terms of Service and Privacy Policy.

| Entry | Console and provider sequence | Destination |
| --- | --- | --- |
| Fresh visit | Hosted sign-in → Console checks `GET /users/me` | Requested page after organization checks |
| Registration required | Refresh configuration → show terms → submit acceptance | Resume the same request |
| Back or Cancel during hosted sign-in | Discard the pending destination → replace the current history entry | BoxLite homepage |
| Sign-in failed | Show the error → retry or choose another account | Resume the validated local link |

A `registration_required` response refreshes the API configuration and opens
the registration form at the current URL, including in a tab opened before
the API enabled the requirement. Ordinary sign-in uses the account check without
a second configuration request. Removing an invalid referral checks the account
again before loading organization features.

If a required configuration refresh stalls for ten seconds, select **Try again** to retry.

New users must tick the checkbox before submitting. The console sends the
versions shown on the form, and a version mismatch refreshes the links and
requires the user to tick again. Cancel uses the existing sign-out flow
without submitting registration. Existing accounts enter without a checkbox.
The welcome dialog does not record acceptance.

Turnstile is a separate check enabled by `TURNSTILE_SITEKEY`. The console
includes a single-use challenge when configured. If the server starts requiring
a challenge while the form is open, the console refreshes the form and asks
the user to complete verification before resubmitting. With neither requirement,
new OIDC users still register automatically. Email ownership verification
remains in the Auth0 login Action.

The console reads the public widget sitekey and `signup` action from `/config`.
Failed or expired challenges are discarded. A lost registration response triggers
another user check before a new challenge is requested. Service failures allow
retry or sign-out without restarting the Auth0 login flow.

Account creation requests time out after 30 seconds; account checks and verification
script loading time out after 10 seconds. A timed-out creation request follows the
same account check as a lost response, without automatically resending the token.
Failed script loads release their shared loader so verification can be retried.

With verification enabled, each newly mounted identity must pass a fresh account
check, even when user data is cached. Once admitted, the console stays mounted
during background revalidation and transient failures, preserving open terminals.
An explicit `registration_required`
or email rejection still blocks access and shows the relevant recovery screen.

When the API rejects account creation with `disposable_email`, `email_required`,
or `invalid_email`, the console explains the email problem and offers
**Sign out and use another email**. These responses do not restart authentication
or offer a retry with the same identity. The explicit action uses the account-switch flow to clear the Console identity
and ask the identity provider to select an account.
Other authorization failures keep their existing error handling.

## Registration and setup entry

See the [interaction walkthrough and screenshots](docs/onboarding-entry/README.md).

Verification and organization preparation share the setup header, neutral surfaces,
and visible status text. The explicit **Create account** action submits the challenge;
Turnstile uses the application theme and a flexible width. Account confirmation and
read failures retain the setup context, with retry and an alternate-account exit.

The Dashboard/Boxes entry resolves owner eligibility and the organization's Box count
before mounting the Console shell. An owner whose organization has no Boxes, running
or stopped, enters Quickstart; everyone else enters Boxes.

Explicit resource deep links retain their destination, and `/dashboard/welcome`
redirects to Quickstart. Decision read failures remain in setup with retry.

Admitted views are preserved during background refresh, and decisions are scoped to
identity and organization. Browser storage never decides the entry page.

### Product analytics preferences

Open the profile menu and choose **Privacy** at `/dashboard/user/privacy`. On a phone, tap your avatar to open the menu.
The bookmark `/dashboard/settings?tab=settings` redirects to the same page.

Each switch shows the signed-in account's choice, which also applies to organizations the account created.

| Switch | Default | What turning it off does |
| --- | --- | --- |
| Usage analytics | On | Stops all analytics, including API usage and [account facts](../api/README.md#account-facts), and preserves the other three switches. |
| Session recordings | On | Stops only masked replay. |
| Error reports | On | Stops only redacted browser errors. |
| Signup attribution | On | Stops sharing the referring site or campaign. |

Either the member or organization creator can disable each feature.
For example, your recording switch can show **On** while the creator's choice keeps recording off in that organization.
The [API relay](../api/README.md#console-recordings-relay) checks every batch.

Turning usage back on restores each saved choice. Without a saved choice, the default applies.
Earlier recording-only withdrawals that deleted the preference row receive the same default.

The upgrade protects existing choices and any switches you save here. Older tabs can still turn collection off. Use the updated Console to turn it back on.

Use these defaults only with synthetic accounts and a local collector pending [release review](../api/README.md#rollout-and-rollback).
The [proposed Privacy Policy changes](console-privacy-notice.md) cover the four settings, including earlier recording withdrawals that left no saved choice.

#### Joining boxlite.ai visits

boxlite.ai links into the Console with `#bl_ph=<anonymous ID>` once a visitor accepts statistics. Before sign-in, the Console keeps a valid ID for the tab and strips it from the URL, leaving any `bl_referrer` for signup attribution. It keeps the ID only when the referrer is the Console's parent domain, so links from email, other sites or tenant previews can't plant one.

With marketing consent, the same fragment can carry `bl_hs=<HubSpot visitor token>`, with or without `bl_ph`. The Console applies the same referrer check and strips it. It sends the token once under signup attribution, so HubSpot can link earlier boxlite.ai visits; see [HubSpot visit linking](../api/README.md#hubspot-visit-linking).

The Console's posthog-js uses the website's project key and `localStorage` persistence. It sets no cookie, because tenant previews on other boxlite.ai subdomains could read a shared one. It stays opted out until the account's choice loads.

| Choice | Console behavior |
| --- | --- |
| None or granted | Opts in, calls `identify(sub, {email})`, then `alias(<website ID>)`, merging the website visits into the person |
| "Off" | Opts out, never identifies and drops the website ID; website visits stay anonymous |

Server events use the same OIDC subject as their distinct ID, so they join that person. Logout calls `posthog.reset()`, so the next sign-in starts from a new anonymous ID.

For identity, `before_send` passes only `$identify`, `$create_alias` and `$groupidentify`. They keep route-template URLs, `$set` and the `$initial_utm_*` fields of `$set_once`.

Identity requests start on the Console's first-party [`/ingest` proxy](../api/README.md#first-party-posthog-proxy). Ad blockers that drop the PostHog host then keep the link.
The SDK sends the website alias immediately because queued requests retain their destination but use the headers active at dispatch.
The Console enables batching only while using the authenticated relay.

When upgrading posthog-js, check that both proxies preserve the SDK's `/flags/?v=4` requests.
The [delivery test](src/lib/tests/posthog-delivery.test.tsx) intercepts real SDK requests for identity, redacted errors and opt-out.
It checks that the initial identity and alias requests carry no bearer token.
The proxy strips credentials before forwarding, including on retries after a host switch.

The Console submits route templates and recognized control actions to the Cloud API. Raw URLs, referral parameters, terminal contents and control text are excluded. Functional feature flags remain available for every choice.

Console analytics sends up to two requests at once and holds up to 16 additional events in memory during rapid interaction. Each queued event keeps its original page and occurrence time. A full queue drops new events. A consent change, an account or organization switch, or leaving the Console clears unsent events.

The Dashboard uses the last confirmed consent while a preference is saving. If the save fails, the preference control shows an error. Once the API confirms a withdrawal, collection stops across the account’s organizations in the Console.

#### Google Tag Manager

When `/config` returns `googleTagManagerId`, the Console loads that container once usage analytics is on. It first pushes Google Consent Mode defaults to `dataLayer`:

| Visitor                                          | Google consent defaults       |
| ------------------------------------------------ | ----------------------------- |
| Global Privacy Control on                        | Everything denied             |
| EEA, UK, Switzerland, Brazil, Crown dependencies | Everything denied             |
| Canada                                           | Analytics granted, ads denied |
| Everywhere else                                  | Everything granted            |

Google receives `page_location` as the route template plus `utm_*` parameters, such as `/dashboard/boxes/:boxId?utm_source=x`, and only the referrer's origin. Each route change pushes `console_page_view` with that URL.

Turning usage analytics off pushes an all-denied consent update. Turning it back on takes effect on the next page load.

#### Session recordings and error reports

The Console loads the bundled recorder only when a fresh organization preference read returns `recordingEnabled: true`.
After the API acknowledges a save, capture pauses until a fresh read confirms the current organization's preferences, even if the save began in another organization.
PostHog project settings control replay availability, sampling and minimum duration.

The Console loads the error reporter only after a fresh `reportsEnabled: true` decision.
It submits pending [signup attribution](../api/README.md#signup-attribution) separately after a fresh `signupEnabled: true` decision.

The Console disables PostHog’s beacon transport because `sendBeacon` cannot carry the [relay](../api/README.md#console-recordings-relay) headers on page exit.
For example, a final error batch needs both the current bearer token and the redacted format marker.

The SDK uses fetch with keepalive for small batches when available. Larger batches can exceed the browser’s shared keepalive budget and may be lost.
The [delivery test](src/lib/tests/posthog-delivery.test.tsx) checks both headers after a token refresh while replay and error batches are queued.

```text
Signed-in member → organization preference
                   ├─ usage off or read failed → no capture or attribution
                   ├─ recording enabled → masked replay → authenticated relay
                   ├─ reports enabled → redacted errors → authenticated relay
                   └─ signup enabled → eligible pending source → API claim
```

The [masking rules](src/lib/replay-masking.ts) protect free text, credentials and customer content by default.

- Mark a reviewed static label on its direct element with `data-replay-label`. Only matching text appears. A label on a parent cannot expose child content.
- Only marked CPU, memory, disk and duration inputs expose bounded numeric values. The initial value and subsequent edits use the same check.
- Mark custom charts with `data-chart`, as the shared `ChartContainer` does. Replay blocks the entire chart so SVG paths cannot reveal measurements in snapshots or updates.
- Terminals, iframes, canvases, videos and file inputs are blocked. Titles, link targets, inline styles and custom data attributes are masked. Layout classes, stylesheet content and selected icon geometry support rendering.
- Page URLs become route templates such as `https://<console>/dashboard/apps/:appId`. The Console excludes logs, network headers and bodies, the SDK configuration containing relay credentials, and first-visit person properties.

Browser error reports keep standard error types, route templates and the identifiers needed to associate an error with its session. The Console drops error messages, stack traces, breadcrumbs and custom metadata, including those on chained causes.

The Console sends the [error format header](../api/README.md#relay-traffic) with the relay token, including after token refresh.
Older tabs lack this header, so the upgraded relay discards their error batches.

Console navigation uses CSS classes for layout because replay masking removes inline styles. Only known destination labels opt into replay text.

An organization switch, token loss, sign-out or disabling both features clears relay credentials and restores the first-party `/ingest` proxy.

### Webhook

The Dashboard shows this page only after it confirms you own the selected
organization and the API reports `webhooksEnabled: true` in `GET /api/config`.
For self-hosted deployments,
[configure Svix on the API](../api/src/webhook/README.md#configuration)
and reload the Dashboard.

Open **Developers → Webhooks** directly below **API Keys** in the sidebar or drawer.
Enter or replace the public HTTPS callback URL and select **Save**.
This single address receives the organization’s Box and Volume events.

While the change syncs, the previous address may still receive deliveries.
**Configured** means BoxLite has confirmed the saved address.
To verify signatures, select **Show** and store the signing secret securely on your receiver.

| Action | What happens |
| --- | --- |
| **Test** | Sends a new signed `svix.ping` message, even when you have a failed event open. |
| **Check again** | Looks up the same test after a timeout. Results expire after five minutes or a callback change. |
| **Refresh** | Fetches recent messages without sending a test. The list also refreshes after a test. |

The spinner stays visible and **Test** stays disabled while the Dashboard waits 1.5 seconds between checks for pending results or HTTP 503.
Results include the HTTP status and duration when available.
Delivery may succeed even if confirmation times out after 30 seconds.

Below **Signing secret**, **Recent messages** lists up to ten messages for
this endpoint, newest first. Each row shows the event, local time and delivery
status. When available, the resource ID and state change help distinguish
events for the same Box or Volume.

Select **Failed** to see only failed deliveries among the messages shown by **All**.
Expand a row with a click, Enter or Space to copy its message ID or the resource ID when available.

For example, two `box.state.updated` messages can share a Box ID.
Use the message ID to find one transition in your receiver logs.

Editing the callback URL keeps the same endpoint, so earlier rows may refer
to a previous destination. Removing the callback and saving a new one starts
a separate history.

To stop deliveries, select the red trash icon beside **Save**, then
choose **Confirm removal**. **Cancel** keeps the callback active.

If existing subscriptions require review, contact support before editing them.
See the [callback API](../api/src/webhook/README.md#organization-callback) for
sync states and test limits.

## Managed checkpoints

**Boxes → Checkpoints** lists reusable disk archives captured from eligible stopped Boxes.
The inventory shows Name, ID, Source Box, Status, Archive size, Created and Actions.
A successful identity lookup distinguishes deleted sources from lookup failures.
Saved disk capacity is not returned by the API and has no placeholder column.

**New Checkpoint** uses the shared form dialog and themed Source Box selector.
Sources must be stopped with matching desired state, without pending transitions,
mounted volumes or attached secrets. Server admission refusals remain in the dialog.
Names are optional; invalid names show their accepted format beside the field.

Ready checkpoints enable **New Box**. Restoration inherits saved execution settings;
success identifies the created Box in a toast and keeps the inventory open.
Deletion requires the exact checkpoint name; refusals retain the draft and deleting records permit cleanup retries.
Capture, restoration and deletion require Box-write permission; read-only members retain inspection.
Queries and dialogs stay scoped to the selected organization, so old results cannot affect a new selection.
API, SDK and CLI recovery remain separate. The mock preview supports capture, restoration and deletion.
See [Checkpoint controls and recovery](#checkpoint-controls-and-recovery) for request states.

## Managed volumes

**Volumes → New Volume** selects Standard storage by default in the shared themed selector. Performance storage
is labeled `Performance (Low-Latency IO) · Contact to apply` and offered only when the API advertises `filestore_enabled`;
unsupported deployments keep the option disabled. The API assigns the underlying Filestore instance. Creation and
Box failures retain the server reason plus non-sensitive HTTP status, error code and Box ID when available.

## SSH access

**Connect via SSH**, beside start/stop, opens a static local-terminal guide.
Opening, closing and copying commands make no SSH or network changes. The guide
uses the shared compact dialog and square code surfaces, with sans-serif interface
text and monospace commands; its header stays fixed while the body scrolls. The overview remains mounted throughout.
Copy actions sit beside step headings rather than in repeated code headers. The
desktop dialog is 760px wide with compact spacing; shorter windows scroll only
the body, keeping the title and close control visible.

### Connection steps

1. Install or update the CLI with the displayed installer.
2. Run `boxlite auth login`, select the API-key method and enter a key for the
   selected organization interactively, not in a copied command.
3. Start the Box and enable **Inbound access** in its existing Network section.
   Run `boxlite ssh <box-id>` to enter a shell directly.
   No second SSH command is needed. Connecting requires Box-write permission and
   local `ssh` and `ssh-keygen`.

This guide targets the direct-login CLI contract. An older CLI that only prints a
connection command must be updated. The CLI manages Ed25519 keys under
`<BOXLITE_HOME>/ssh/remote/<scope>/<box-id>/`, scoped by CLI home, context, endpoint
and organization. Healthy matching configurations are reused without replacement;
disabled saved SSH is enabled. A different host identity fails rather than being
silently overwritten. The first managed configuration can replace previous SSH
accounts and host identity and disconnect existing clients. Previously downloaded
browser keys are not imported.

OpenSSH is launched with a CLI-managed known-hosts file and strict host-key
checking. Users do not copy a printed SSH command or manually accept a fingerprint.

The Dashboard no longer generates/downloads private keys, asks for a key-file path,
stores SSH path preferences, or offers a configuration-reset flow. The guide is
readable regardless of live SSH status; it does not claim to detect CLI installation,
login, successful setup or a completed connection.

Commands are deliberately short: the CLI default endpoint is the hosted API,
`https://api.boxlite.ai`, and successful login caches the organization's routing
prefix. Bare login writes the selected CLI context; the guide does not isolate
existing CLI state or override exported `BOXLITE_*` variables. Its muted docs line
points users working with other organizations or an existing CLI setup to the
[SSH guide](https://docs.boxlite.ai/cloud/ssh). The browser does not
detect these cases. Box IDs are validated before inclusion in commands.

Dashboard does not duplicate the CLI's identity-file paths, known-hosts handling
or system OpenSSH invocation. Default login does not edit `~/.ssh/config`.

### Saved access and status

The Network section's SSH switch still only enables/disables saved configuration;
it never generates credentials or changes inbound. Missing configuration directs
users to CLI setup. Only running Boxes with `WRITE_BOXES` can be toggled; unknown
status cannot be toggled. Read-only members can inspect status and static guidance.

Status refreshes on demand, focus and every 30 seconds while visible and idle.
Reads defer during mutations; stale responses after lifecycle, permission, account,
endpoint or organization changes are ignored. Mutations are not retried automatically.
The guide contains no preparation or network action buttons.

Direct cloud login opens a public tunnel protected by SSH authentication and
requires server tunnel support and inbound access. Exiting SSH closes local
forwarding but leaves the public tunnel declaration open; revoke it with
`boxlite network tunnel BOX PORT --revoke` using the same context and organization.

The MSW preview exercises guide and navigation state. Run `make test:apps:dashboard FILTER=SSH` for focused checks.
A real CLI, SSH server or cloud handshake requires separate verification.

## Box overview and terminal

Open **Overview** at `/dashboard/boxes/:boxId`. Use **Terminal** (`/terminal`) for a shell,
[**Metrics**](#reading-box-metrics) (`/metrics`) for charts and [**Audit**](#audit) (`/audit`) for Box events.
Each page keeps the shared identity, lifecycle actions, SSH controls and navigation.

Usage tooltips and Box audit events show English dates and times in your local time zone.
The organization-wide Audit page uses your browser’s language.

The Volumes table shows the source volume and subdirectory, the mount path inside the Box and its access mode.
For example, `customer-data/acme` mounted at `/data` with **Read-only** access lets the Box read that subdirectory.
Select **All volumes** in the heading to open the organization’s volume list.

Terminal uses the available content height. Its toolbar includes the themed text-size
selector, Clear terminal, Scroll to bottom, Maximize and Restore controls.
Sizes are 12, 13, 14 and 16px; resizing and maximizing preserve the mounted shell buffer.
Covered application controls become inert while maximized. Escape remains terminal input.
For a stopped Box, members with write access can choose **Start Box** in the terminal panel.
See [Terminal viewport controls](#terminal-viewport-controls) for font and restoration behavior.

Only an explicit execution-exit frame reports **Session ended**. A dropped
socket reports **Connection lost**, and connection establishment times out after
30 seconds. Failed attempts request shell deletion, including shells whose start
finishes after timeout or unmount. Cleanup is best-effort if the API refuses it.
**Reconnect** starts a fresh shell. Leaving Terminal for Overview ends its shell;
returning starts another one.

Container resize notifications coalesce into one animation-frame measurement,
skip hidden containers, and send only changed character dimensions. Font readiness
also schedules a fit. These checks bound layout work; they do not establish
producer backpressure or a throughput benchmark.

Run `make test:apps:dashboard FILTER=Box` for box page, session,
and lifecycle checks. The local UI preview may use a simulated transport and
does not prove live guest-shell connectivity.

## Audit

**Audit** sits under Organization and lists the organization's events newest first.
Each Box's **Audit** tab lists the same events for that Box only, without the Target column.

Both read `GET /audit/organizations/{organizationId}` with `userVisible=true`; the Box tab
adds `targetType=box&targetId={boxId}` with the Box's resolved ID, so a route that names the
Box still finds its events.

One list, `CONSOLE_AUDIT_EVENTS` in `apps/shared/audit-events.ts`,
names the shown events and their labels: the API filters by it and the console labels rows
from it, so adding an event is one edit.

It covers Box create, start, stop and delete; API
key, Volume and invitation create and delete; member removal and role change. Exec, file
transfer, SSH, tunnels and platform administration stay in the store but are not shown.
Box delete and stop record the Box's ID even when the caller names the Box.

On short screens, scroll past the filters to reach the event list. Both Audit views
reserve space for events so the filters and pagination cannot squeeze the list out of view.

Rows show time, actor, a verb such as **Created** or **Invited**, the target type and ID,
and **Succeeded**, **Failed**, or **Unknown** for a request still running or one that ended
without a recorded status. Targets are plain text, not links: a deleted Box has no page,
and its history stays readable here by ID. Clicking a row or its **View details** button opens
a side panel with the event's details: source, IP address, user agent, copyable target
identifier (**API key name** for API key events, **Target ID** otherwise) and event ID, the
error for a failure, and the request fields the API recorded, with secret values already masked.
Empty permission or assigned-role lists are shown as **None**, and API key creation without an
explicit `permissions` field is labeled **Default** when request metadata is present.
Both entries need the `read:audit_logs` permission; members without it see neither, and
opening either URL directly shows a request to ask an administrator instead of a failed read.

Filters narrow from a time range to a resource type, then to that type's actions and one
resource ID (or key name for API keys), all drawn from the same list and sent as `targetType`,
`action` and `targetId`. API key names are unique per user within an organization rather than
organization-wide, so filtering by a key name can combine events from different members' keys.
Historical name-based Box deletes and failed stops stored the supplied Box name instead of the
Box ID; exact Box ID searches omit those older records, which can still be found by searching
their stored name in the organization Audit view.

Changing filters closes event details and clears previous rows while the new query loads.
Paging within the same scope keeps the current rows until the next page arrives.
Changing the type clears its action and ID, and the ID applies after typing pauses.

The Box tab fixes the type and ID. Filter by date range or action and use the Box's
**Refresh** button to reload events. On narrow screens the date picker stacks
quick ranges above the calendar and events appear as cards.

**No matching events** describes an empty filtered result without fetching the full
history. With no filters, an empty first page shows **No events for this Box**.

If a request fails, **Retry** reads the same page with the same filters.
On later pages, **Previous** returns to the preceding page even if the current page failed to load.
A failed refresh keeps the events you already loaded.

Press Escape in event details to return to **View details**. The pager follows the
last row of a short Box history. Long lists scroll inside the page, and a new page
or filter returns the list to the first row.

Pages hold 25 events. Direct jumps past OpenSearch's 10,000-hit offset window
are disabled until cursor pagination reaches
the adjacent page. `start:mock` serves events of every shown type across several pages.

## ASCII action buttons

Use `AsciiButton` from `components/ascii` for console actions. It delegates to
`ui/button`, which owns the shared geometry, typography, focus, and disabled
styles; raw buttons remain appropriate for tabs and custom choices. Use native
links for route navigation.

| Purpose                        | Variant / size            | Appearance                                |
| --- | --- | --- |
| Main create or submit action | `primary` / default | Theme action fill, 36px by default |
| Row action                     | `quiet` / `sm`            | 28px high, neutral hover                 |
| Icon action or overflow menu   | `quiet` / `icon`          | 28px square; `icon-lg` is 40px for mobile |
| Destructive row action         | `quiet-danger` / `sm` or `icon` | Red text/icon, subtle hover        |
| Final destructive confirmation | `dangerSolid`             | Solid red                                 |

Use the shared sans-serif face and theme colors. Navigation controls and Box cards use rounded edges to group related actions.
Hover styles apply only to enabled controls.

Keyboard focus uses a contrasting outline in both themes. Keep mobile primary actions easy to reach.

Import operation icons from `components/ui/icon`, whose aliases all use the
bundled Lucide outline collection with a default 1.3px stroke. Give icon-only actions an `aria-label`, retain helpful
titles, and forward native props/ref through wrappers used by Radix triggers.
Choose variants and sizes instead of copying hover, padding, or border classes.

## Page width and alignment

Normal dashboard pages use the `page-container` class from `src/index.css`.
Side padding grows from 16px on phones to 24px at 768px and 32px at 1160px.

The Boxes toolbar, results and inspector share the available workspace width. Opening Terminal reduces the number of visible rows while keeping the same columns.

The root reserves scrollbar space so short and long pages share both content edges.
When stable gutters are supported, modal scroll locks do not add another body
margin for that same space. Browsers without support retain the lock's fallback.

Apply it once to a page root, or use `PageHeader` and `PageContent`, which share
the same rule. Keep banners, tabs, tables, and Quickstart panels aligned to
those edges; do not add another page-level width or horizontal padding inside
them. Individual inputs and explanatory text can retain readable width limits.
Dialogs and the dedicated fullscreen terminal have their own sizing because they
are separate surfaces.

## SDK and CLI quickstart readability

The walkthrough uses a dedicated `quickstart-code` type style: 14px monospaced
text, 24px line height, normal letter spacing and preserved indentation. The
10px tracked label style is reserved for labels. Code panes scroll horizontally
instead of wrapping commands; longer sections show up to 420px before scrolling.

File and local-terminal headers keep copy actions separate from the code.
Keep the scrollable `<pre>` mounted while syntax highlighting loads.
Replacing only its contents preserves keyboard focus and scroll position without taking focus back from another control.

Installation commands use the package manager's current release without fixed
version numbers. Python uses `--upgrade` to update existing installations. Rust
uses a quoted wildcard requirement followed by `cargo update -p boxlite` to
replace older dependency constraints and refresh an existing lockfile,
and the example supplies the current tunnel API's `TunnelOptions`. The
C SDK command requires curl, jq and tar, and selects the first stable release
with a matching platform archive among GitHub's 100 most recent releases,
ordered by publication time. A
new release without its C archive is skipped; no match stops the download.
Extraction completes in a temporary directory before replacing `boxlite-c-sdk`.
Failed extraction preserves the previous SDK. A failed or interrupted
replacement restores it when possible. If restoration fails, the previous SDK
is retained in the staging directory and its path is printed to stderr.
Displayed and copied
commands both come from `src/lib/quickstart/interfaces.json`.

## Quickstart catalog

Coder Universal is no longer offered as a quickstart template. Its preset
requested 30 GB of disk, which exceeds a 10 GB per-box disk ceiling. Removing
the preset avoids offering a configuration those organizations cannot create;
its disk request has not been reduced without runtime validation. Existing
boxes and custom-image support are unaffected. Old `?template=coder` links use
the picker's existing unknown-template fallback and select Python.

## Region names

The console resolves shared-region names through `GET /api/shared-regions`.
An unknown region keeps its stored ID as the display fallback. Region names do
not depend on the selected organization, so switching organizations does not
refetch this list.

## Billing plans

Billing names the selected organization above its four tabs. Overview waits
for the subscription and wallet before showing the owner's figures.
The first row, **Subscribed Plan**, shows the renewal, trial end or scheduled
change below the plan name. **View plans** opens the public comparison.
Owners can cancel or keep a subscription beside that button.

The second row shows **Settled credit balance** using `balanceCents` from
`GET /organization/:id/wallet`. It includes active plan credit and reflects any debt.
Choose **View wallet** to manage funding and see available credit after pending usage
charges (`ongoingBalanceCents`).

The third row groups active `creditDetails` by source. **Plan Included Credits**,
**Granted Credits** and **Purchased Credits** each show the remaining amount and
how much of the original amount has been used. Two grants of $30 and $50 with
$20 and $40 remaining show $60 left and $20 used out of $80. Exhausted and
expired entries drop out of these figures. An unlimited plan reads **Unlimited**.

**Credit detail** lists each active entry in wallet order. The two grants
above appear on separate rows with their original amounts ($30 and $50) and
usage (33.33% and 20%). Dates use the browser's local time. **Never** means
the entry has no expiration date. Below 768 px, **Credits** labels the original
amount, **Usage** shows only the percentage and dates use `2026-12-31` format.
Scroll the table horizontally to see both dates. Tablets and larger screens
show **Credits received**, a segmented usage bar and dates like **Dec 31, 2026**.

On **Plans**, check the organization's current CPU, memory and disk limits
before choosing a Box size. The plan table shows published sizes for comparison.
The running count and timeline in **Usage** measure activity.

Stopped Boxes count toward the total Box allowance. For example, 12 running
Boxes and eight stopped Boxes fill a 20-Box allowance. Deleting an unused
Box frees a place.

See [subscription plans](docs/subscription-cards/README.md) for source facts,
frontend presentation, catalogue-price checks and the local mock preview.

### Plan changes and payment recovery

On **Plans**, choose **Upgrade** to review the change for the named organization.
The confirmation compares monthly prices, included usage and total Boxes.
First-time subscribers see only the selected plan.

Choose **Compare plans** to review other options without submitting a change.
The monthly price keeps cents, so $10.99 appears as $10.99 on every step.
Billing calculates the final charge and any adjustments.

For example, use all $1,000 of included usage on a $100 monthly plan
to get 10 times the pay-as-you-go usage per dollar. The available wallet
balance already accounts for pending usage charges.

Switching from a free trial to a different plan starts a paid month on payment.
The invoice forfeits unused trial quota, even when the new plan costs less.
A paid downgrade still takes effect at the cycle boundary.

Billing can resume a confirmed selection once after card setup.
Another owner adding a card can satisfy the organization-wide card check.

Plan changes, card setup and wallet top-ups accept only absolute HTTPS checkout
links. A plan change can also succeed with an empty response body when the
change applies directly.

JSON `null` and `""` leave a purchase unconfirmed. If the response is unclear
or the payment link is invalid, check Billing history before trying again.

| When | Billing action | Purchase |
| --- | --- | --- |
| Card setup opens | Save the selection in this tab for 30 minutes. | Wait for return. |
| Owner returns | Verify the account, organization and owner role. Retry a failed role lookup on request. | Stop on mismatch or expiry. |
| Wallet shows no card | Check again after one second and once more a second later. | Stop if still missing. |
| Card is present | Verify the source plan and expiry again. Consume the selection and save a payment warning before sending. | Submit once if all checks pass. |
| Bank requests authentication or the response is lost | Show **Payment unconfirmed** and refresh the plan and wallet on return. | Block new purchases across plans. |
| Request still running | **Payment in progress** appears when the owner returns to Billing in the same tab. | Wait for the request to finish. |
| Outcome remains unclear | Open **Wallet → Billing history**. Wait for a successful invoice lookup started after the payment request finished. | Acknowledgment sends no payment. |

A scheduled plan change or cancellation can alter the terms shown during confirmation.
If those terms change before submission or during card setup, review the current plan again.

The warning survives reloads for this account and organization through session
storage. Closing the tab ends the handoff. This protection cannot coordinate
purchases from another tab or device.

The [before](docs/subscription-cards/upgrade-return-before.png) and
[after](docs/subscription-cards/upgrade-return-after.png) views show Billing
after the same simulated card setup.

## Commands

Run these from `apps/`:

| Command                                 | What it does                                                      |
| --------------------------------------- | ----------------------------------------------------------------- |
| `yarn nx run dashboard:dev`             | Dev server on `:3000`, proxying `/api` to `http://localhost:3001` |
| `yarn nx run dashboard:build`           | Production build, with a typecheck pass                           |
| `yarn nx run dashboard:test`            | Vitest suite                                                      |
| `yarn nx run dashboard:test --coverage` | Same, writing lcov to `target/coverage/dashboard`                 |

`npm run start:mock` (from `apps/`) serves the console against the MSW handlers
in `src/mocks`, with no backend and no login. Its `VITE_BASE_API_URL` must end in
`/api`: `ConfigProvider` appends routes to that base directly, while the
handlers are mounted under `VITE_API_URL`. When the two disagree, `/config`
goes unanswered and the Console waits for configuration.

The Apps preview includes a live `demo-shop` and a draft `starter`. Create an App
or open its detail tabs to explore it. Deleting an App moves it to **Recently
deleted**. Choose **Restore** there or **Undo** in the notification to bring it
back, or choose **Delete** to permanently remove it from the current preview.
Reloading the preview resets the sample data. Runtime operations require
the Cloud Apps API.

The image catalog mock answers the way the API does, so the console can be
judged against real refusals rather than happy paths: a tenant image is listed
under the name its reference normalises to (`python` is
`docker.io/library/python`, the rule `src/lib/image-ref.ts` mirrors), removing
one is refused with 409 while any box not destroyed still references it, and
the 409 names those boxes by id, not by name. Pinning a tag refuses OCI-invalid
names and any existing name, even one bound to the same version, and an unpin
writes no history event.

Registry credentials and box creation are mocked on the same terms. A
credential is unique per registry and repository prefix, and removing one is
refused while a box pulls through it. A box created from the console shows a
first pull for a few seconds, then starts; reaching STARTED is what adds its
image to the catalog, as the API's registrar does. `localStorage
['registries-unsupported'] = '1'` answers the credential list with 501, as a
deploy without a secret store does.

`DASHBOARD_API_PROXY_TARGET` points the dev server at a remote API
(`https://dev.boxlite.ai`) through the same-origin proxy, so the browser never
makes a CORS-gated request.

The dev server forwards the PostHog proxy, `/ingest`, to the same target. It
works only when that target serves the Console as well as the API, as the local
stack and `https://dev.boxlite.ai` do. A public API host such as
`https://api.boxlite.ai` serves every path under `/api`, so `/ingest` returns
404 there and posthog-js identity calls fail.

`@nx/vite` infers the test command from the `test` block in `vite.config.mts`.
Keep that block for [CI coverage](../../.github/workflows/README.md).

Unit tests skip PostCSS and Tailwind. Vitest replaces stylesheets with empty text,
so loading `tailwind.config.js` would only add seconds of blocking work and push
other tests past their five-second limit.

The `css` setting in `vite.config.mts` turns PostCSS off only while Vitest runs;
development and production builds load it. Check Tailwind output in the
[browser checks](#dashboard-quality-checks), not in a unit test.

The [dashboard test inputs](project.json) run a [Node script](scripts/hash-artwork.mjs) to track artwork outside the Nx workspace.
It hashes sorted paths and contents for the [logo kit](../../assets/logo/README.md), its export scripts, the CLI logo and both CLI favicons.
Adding, renaming, changing or removing artwork invalidates the cached result without relying on shell globs or system checksum tools.

Run `make test:apps:dashboard FILTER='BoxLite artwork'` from the repository root to check those files.

## Creation can finish before startup

Template creation and the ordinary create dialog share `useCreateBoxMutation`.
The Box API creates the resource before waiting up to 30 seconds for it to
start. A cold image pull can exceed that wait while continuing in the background.

| Stage | Result | Dashboard action |
| --- | --- | --- |
| Create request | HTTP 201 with `box_id` or HTTP 408 with `boxId` | End submission and open that Box in the selected organization. |
| Create request | Missing or invalid ID, or another error status | Leave the form open and report the error. |
| Details read | Box is still transitioning | Poll the same Box every three seconds. |
| Details read | Box is unavailable | **Retry** repeats only the read for that ID. |

The dashboard never infers creation from a name or error message.

### Reading resource state

An image's reference list covers up to 200 Boxes. Even an empty result cannot
rule out a checkpoint. Check the blocker reported by the removal request.

A successful member removal or organization rename survives a failed list
refresh. **Retry** reloads the list without submitting the change again.
Audit and recently deleted Apps also distinguish unavailable data from empty results.

In Audit, **All time** removes both date bounds. **Apply time range** replaces
a preset with the actual local interval, even if only the time changed.
Usage reports require bounded dates.

## Finding your way around

Choose a resource from the sidebar, then search and act on the collection. Boxes offers a card grid and a comparison table.

Search and actions belong to their resource collections. The console has no command
palette duplicating those controls.

## Wallet history

Owners can choose a preset or enter a custom amount under **Add funds**.
Tabbing through the custom field keeps the preset selected until you edit the
amount. Top-ups accept $10 through $1,000,000.

The discount reflects the selected amount, including rounding and the
$0.50 minimum charge.

**Auto-reload** accepts nonnegative values up to $1,000,000. Set the target at
least $10 above the threshold, or set both amounts to zero to turn it off.

A wallet refresh preserves unsaved auto-reload amounts. Saving applies the submitted values and retains any edits made while the save was pending.

Invoices and credit activity use separate, paginated tabs.
Tab into either history and use the arrow keys to scroll through its rows and columns.
On narrow screens the history scrolls within the page, keeping the payment controls in view.

## Card setup and promo redemption

**Add payment method** and **Top up** open Stripe in a separate tab.
When the browser blocks that tab or it closes before checkout loads,
choose **Open Stripe** to use the same checkout link.

### Managing saved cards

The **Payment methods** panel lists every saved card. The default card is
listed first with a **Default** badge and has no actions; the other cards keep
the API's order. Each other card has a `⋯` menu with **Set as default** and
**Remove**; removal asks for confirmation first. The last row of the panel holds
**Add payment method**, which runs the card setup flow above. A newly added
card becomes the default.

Renewals and top-ups always need a default card, so the panel offers no way to
remove it; the billing API itself would accept the removal. With one saved
card, that card is the default, so it cannot be removed either.

Both actions go through `useSetDefaultPaymentMethodMutation` and
`useRemovePaymentMethodMutation`. Success refreshes the payment methods, wallet
and plan queries, and the list itself shows the result, so there is no success
toast. Failure shows an error toast and leaves the list as it was.

Each endpoint accepts repeated identical requests. Changing the default and removing a card are different operations.
The menus wait for the current change and its refresh so an old row cannot remove the new default.

The mock preview keeps its saved cards in memory, so both actions work there
until the page reloads.

Codes entered in Wallet redeem through `useRedeemCouponMutation`. Success invalidates
wallet, transactions, invoices, plan, and usage so the next view reflects the
server's result.

### Coupon links

The bookmark `/dashboard/billing/wallet` opens `/dashboard/billing?tab=wallet`.
It discards the query and fragment so opening a bookmark cannot submit a coupon.

Share `https://<console>/redeem?code=CODE` to hand out a coupon. The `/redeem`
route opens `/dashboard/billing?tab=wallet&code=CODE`. Signed-out visitors sign
in first, and the sign-in return path keeps the query.

Wallet submits a reward claim when the signed-in user has a verified email and
owns their only organization. An owner with multiple organizations can switch
organizations from Wallet and confirm the claim there. The link keeps its coupon
code across the switch. If Billing cannot verify membership, select **Retry**.
Codes entered under **Have a coupon code?** redeem independently.

When Commerce accepts the claim, Wallet clears `code` from the URL and prompts
the user to add a card. An organization with a card on file can proceed directly
to processing. Reopening Wallet in the same tab checks pending claims for the
active account and organization using their original event IDs. Coupon codes
with different capitalization or surrounding spaces share an event ID.

An unconfirmed claim can be retried. A rejection at submission keeps the code
available for another attempt. Once Commerce records a failed or skipped outcome,
Wallet closes the claim form and shows the failure. For example, a coupon can
expire or reach its redemption limit while the organization waits to add a card.
In the mock preview, `ACME50` returns a pending claim and an unknown code returns
`coupon_not_found`.

## A choice says what it does, and shows which one is picked

The quickstart offers two paths, so each card names its outcome ("Build an app
online — get a public URL" against "Run untrusted code — an isolated box") and
the picked one is drawn, not merely implied. The prompt it hands out carries the
endpoint the reader will actually use: `getRestApiUrl` resolves production's
origin even when the console itself is running against a mock, because the
prompt is pasted into someone's shell, not into this app.

## Selection follows the action, not the row count

Check a Box in List or Card view, or choose **Select page** to check every eligible Box on this page.
Use Tab and Space to toggle a checkbox. Inspecting a Box leaves the checkboxes alone.

| Action | Eligible Boxes | Required permission |
| --- | --- | --- |
| **Start** | Stopped | Write Boxes |
| **Stop** | Running | Write Boxes |
| **Delete** | Available for deletion | Delete Boxes |

A Box needs at least one available action to be selectable. Busy Boxes and those being deleted cannot be checked.

Each button counts its own targets. With both permissions, checking one running and one stopped Box offers **Start 1**, **Stop 1** and **Delete 2**.

**Delete** lists the names for confirmation. Deletion permanently removes each listed Box and everything on its disk.

A refresh locks actions until it succeeds. If the deletion list changes, review the names again.

**Clear** unchecks all Boxes. Changing the filter, page, page size or organization also clears the selection.

Submitting an action clears its targets and sends one request at a time.
For example, select two stopped Boxes named `batch` and `worker`.

| Step | Operator or server | Dashboard |
| --- | --- | --- |
| 1 | Choose **Start 2** | Sends the request for `batch` and queues `worker` |
| 2 | Choose **Cancel** before the reply | Waits for the request already sent |
| 3 | The server accepts the request for `batch` | Skips `worker` and reports one accepted, zero failed and one skipped |

Leaving the page or switching organization also stops the queue.
If a refresh still locks the list when a request finishes, the dashboard skips the remaining requests.
Review the refreshed list before retrying.

The result counts requests accepted, failed and skipped. Failed requests include the Box name and a reason.

Acceptance means the server received the request. Check each Box’s status to follow the operation.

## Empty-state presentation

Resource inventories retain their page header and toolbar when empty.
Creation stays in the toolbar under its existing permission guard; guidance explains the next step.
Search misses offer Clear filter. Loading and failed requests use distinct shared states.
Refresh failures preserve cached data and expose Retry.
See [Resource request feedback](#resource-request-feedback) and [Contextual documentation links](#contextual-documentation-links).

## Images and private registries

**Images** opens one page with two tabs, **Images** and **Private registries**, at every width.
The catalog opens at `/dashboard/images`. Pull errors link directly to the second tab at `/dashboard/images/registries`,
and the sidebar marks Images as current on both.

The alias `/dashboard/registries` redirects there. The static `registries` segment is routed before `:idOrRef`,
as the API orders its routes, or it would read as an image named "registries".

## A list with no create says how its rows arrive

The API has no create for an image: one enters the catalog when a box first
starts from it. So the Images page has no "New image" button, which would
promise a registration step that does not exist. Each destination has a description below its title.
Private registries provides credential setup with one toolbar Connect
action, including an empty list. Images has no independent New box action; use
Boxes to start from a new reference, or a catalog row action to prefill its image.
Quota information shows custom-image count and total image size separately.
“How to add an image” opens the task-specific Use your own image guide.
Feature descriptions carry definitions, and empty states give a brief next action.
The list and usage refresh on mount and every 30 seconds in the foreground,
since image registration may finish after the Box startup notification.
Quickstart remains readable without Box write permission; its console creation
button is disabled with an explanation, and the creation handler checks permission.
Unavailable membership is distinguished from denied permission and offers a full-page
reload to retry the provider fetch without racing an organization switch.
Recovery preserves the console method, template and Box name in the Quickstart
URL; generated credentials stay ephemeral, and restored names retain validation.

Images lists only rows returned by the image catalog API: the organization's
registered images and the operator-configured system images. Quickstart's
public templates are recommendations and do not add rows, search results, or
counts to Images. An empty or failed catalog response must not insert templates
as a fallback. A template image appears here once the API returns it as an
organization or system image.

For members allowed to create boxes, every row offers "New box". If its reference
matches a Quickstart template, the action opens that template with its startup
configuration; otherwise it opens the shared create dialog with the image filled
in. Matching a template does not change an image's ownership or removability.
System images remain non-removable and do not count against the organization's
image limit; usage comes from the separate usage API, not the displayed row count.

A new organization with the default system-image configuration sees `base`,
`python`, and `node`, with zero organization image slots used. The operator may
configure additional system images, so three is not a fixed UI limit.

## A state the API records once is told in the past tense

Some fields are set once and never cleared. `upstreamMissingAt` is written the
first time a pull finds a digest gone from its registry, and nothing resets it
if the registry gets it back. The image page therefore says "Gone upstream", with the observation time and
cache-dependent startup guidance available on hover, focus, or in version
details, rather than a present-tense "Missing" that becomes false when the registry recovers.
Likewise the pin history says "unpins are not recorded", because the API
writes no event when a tag is unpinned, and a history that dropped a tag
without saying so would look like a bug.

Pinning checks what the API will refuse before sending: a name that is not OCI
tag syntax, and a name already pinned, which the API refuses even for the same
version because there is no move. Repointing a tag is an unpin and a pin, and
the Pin dialog explains this rule.

The same page lists every box that still references the image, stopped ones
included: those are exactly the boxes that block its removal. And who pinned a
tag is a member's name, or "first pull", never an identity-provider id.

## A failure carries the way to its fix

When the API's reason names something the reader can fix on another page, the
page showing the failure links there, already pointed at the fix. A box whose
private pull was refused for want of a credential shows "Connect a registry for
quay.io", which opens the credential form with that registry chosen
(`/dashboard/images/registries?connect=quay.io`). The match is on the API's
own wording, so it is tested against that wording, and an unrelated error gets
no link.

The same goes for slow states the API reports: a box creating during its
first pull says PULLING IMAGE, not STARTING, so a minute in that state reads as
work rather than a hang. And a box's image links to its catalog entry once a
start has put it there.

## Private registries say what to fetch, and what a credential covers

A credential is write-only once saved, and nothing can test it, so the form is
where it has to be right. It is built per registry: GitHub, Docker Hub, Quay
and each Container Registry host get their own steps (where to make the token,
which scope, what the username is), and the scope a credential will cover is
shown as it is typed (`ghcr.io/acme/*`), with an unterminated prefix completed
rather than refused.

Select a provider from **Presets** or type a hostname in
**Registry**. For a custom registry, enter its lowercase domain name and the
username and pull token it issued. The registry must use HTTPS and serve its
Bearer token endpoint on the same host.

The **Connect a registry** link on a Box with a failed private pull opens the
form with the registry hostname filled in, including custom hostnames.

Refusals are named in the reader's terms: a duplicate says which scope already
has a credential, and a removal refused because boxes pull through it names
those boxes rather than their ids. A deploy with no secret store answers 501,
which is a state of the environment, not an error, so the panel says private
registries are off there and offers nothing to connect.

## Registry login tests

In Images → Registries, **UPDATE** replaces a credential's username and password/token without destroying dependent Boxes.
It requires registry write permission, preloads the username and leaves the masked secret empty.
The registry and repository prefix stay fixed; enter a replacement secret and choose **Save changes**.

The UPDATE action uses the shared small ASCII button, matching image-row actions and the adjacent removal button's height.

Closing or completing the form clears its secret; failed submissions preserve the form for retry.
Closing a pending save clears inputs and mutation state without cancelling the request.
Save and row mutation actions remain disabled until it settles; an earlier completion never closes a subsequently opened form.

New private pulls check the current credential version and stop reusing old-version tokens after update commits.
Pulls already in progress may finish; the upstream token itself is not revoked.

Registry query and mutation tests use a real QueryClient with mocked API calls.
They verify organization isolation, refusal before sending an unscoped request,
and invalidation after successful changes. Page tests cover confirmation and
failed submissions, and API client tests check that removal refusals retain
their message through the shared interceptor. Panel tests cover the masked
secret and its cleanup on close, prefix completion, the `?connect=` link,
duplicates, updates with fixed scope, write permissions, and refusals named by box.

## Console API key permissions and expiration

**New API key** defaults to **30 days**. Owners start with **All standard
permissions**. Other members start with **All available permissions**.
Every preset excludes webhook management.

Only owners can select **Adjust permissions → Webhooks → Manage webhooks**
to grant `write:webhooks`. The key can manage the callback, reveal the signing secret,
send tests and subscribe to organization-wide Box and Volume events
even without `read:volumes`. To issue a dedicated webhook key, clear the other
permissions. See [webhook management access](../api/src/webhook/README.md#webhook-management-access).

The Console includes new schema permissions when it is built with the updated
API client.

To issue a narrower key, select **Operate boxes**, **Manage box lifecycle** or
**Use boxes with volumes**. Each of these presets requires every scope in its
bundle, and an unavailable preset lists the missing scopes.

**Adjust permissions** shows each grant in its resource group. Permissions
without a dedicated group appear under **Other permissions**. Manual changes
select **Custom access**, and technical scope identifiers are available in
expandable details.

A permissions refresh preserves the draft without adding new grants. Losing
owner access clears a pending webhook grant. Reselecting the default preset
also clears it.

Empty and revoked selections block creation. Creation also waits for permissions
to load, and a refresh is available after a failure.

Permissions apply across the organization.

Each named option shows its permission count. Selecting a valid preset displays
**This preset includes N permissions** and its constituent permission labels without
opening advanced settings. For example, **Use boxes with volumes · 3 permissions**
includes Operate boxes, View volumes, and Manage volumes. Switching presets replaces
the selected bundle; it does not accumulate permissions from earlier choices.
Preset previews: [desktop](../../docs/contributing/investigations/assets/api-key-access-presets/desktop.png)
and [390px viewport](../../docs/contributing/investigations/assets/api-key-access-presets/narrow.png).

Custom access, default presets and resource groups show selected/available counts, such as
**13/13 permissions selected** and **3/3 selected**. Implicit Box reading is excluded.

Manual complete selections also show **All available permissions selected**.
When the available set changes, the form switches to **Custom access** if
the draft differs from the default preset. The form drops revoked App and
webhook permissions. Other unavailable selections block creation until you
remove them and do not count toward the available total.

Loading and errors hide stale counts.
Selection completeness previews: [before](../../docs/contributing/investigations/assets/api-key-all-permissions/before.png),
[all selected](../../docs/contributing/investigations/assets/api-key-all-permissions/after.png),
and [390px viewport](../../docs/contributing/investigations/assets/api-key-all-permissions/narrow.png).
Box reading is implicit and cannot be disabled in this form. Managing image aliases
includes alias deletion; using an image does not automatically require catalog access.

The Apps group offers independent read, write and delete access. For example,
`boxlite app status` needs read access and `boxlite app deploy` also needs write
access. Permission labels and the key inventory summarize these grants with the
same Apps group.

Users can explicitly select **No expiration**, 90 days or one year. Existing keys
and Quickstart defaults are unchanged. A successful creation displays the returned
permissions and expiration with a one-time secret. Absolute expiration dates use English formatting while retaining the browser’s local timezone. The secret is a selectable, horizontally scrollable single line with a fixed copy icon on its right; copy success is announced and failure preserves manual selection and retry. Copy is explicit and does not
close the result. Closing the dialog or switching organization discards the secret
and ignores late responses. Permission changes invalidate in-flight results.
Background membership refreshes
preserve the open draft and completed secret when the granted scopes remain unchanged.
Overlapping membership requests apply only the latest response or failure. Known request failures
retain the draft; uncertain network/server outcomes require checking the list
before creating another key.

The list uses the same permission labels and preserves unknown API scopes. Expired
keys are marked **Expired**; permanent keys show **No expiration**. The backend
continues to validate grants and expiration; frontend options are not authorization.
The API/SDK can also supply an explicit permissions array. A non-owner can select
assigned member-read permission, but the Console does not offer member-write.

The mock preview uses synthetic, organization-scoped keys held only in memory.
Create, list, duplicate-name refusal and revoke are supported; reload resets them.
Mock results do not verify live authorization or expiration enforcement.

Creation-result layout: [light](../../docs/contributing/investigations/assets/api-key-result/light.png), [dark](../../docs/contributing/investigations/assets/api-key-result/dark.png), [390px viewport](../../docs/contributing/investigations/assets/api-key-result/narrow.png). These captures contain synthetic MSW keys only.

Visual review: [before](../../docs/contributing/investigations/assets/api-key-access/before.png),
[default form](../../docs/contributing/investigations/assets/api-key-access/after.png), and
[access presets](../../docs/contributing/investigations/assets/api-key-access/presets.png).
These captures use synthetic mock data. Open API Keys → New API key, enter a name,
choose Access, and expand Adjust permissions only when a preset does not fit.

## Every invitee joins as an owner

An organization has no finer roles yet, so inviting asks only for an email
address: a role picker would offer choices the product does not have. For the
same reason a pending invitation can be cancelled but not edited, and a member
can be removed but not given another role. The member whose personal
organization this is has no remove action, because the API refuses that
removal.

**Organization → Settings** opens two tabs. **General** shows the name and ID in Organization details.
Eligible owners can also see [Referrals](#referral-links).

**Members** lists members and outgoing invitations with Member, Invited, and Expired statuses.
Below 768px, each entry stacks the email, status and role, plus the sender and expiration for invitations.
Resizing keeps the same page, open action menu and keyboard focus.

Owners can invite people, remove members and cancel invitations.
Expired invitations offer **Remove** with confirmation and **Resend**.
Resending creates an invitation with the same permissions and the current default lifetime, then removes the expired record.

If creation fails, the old row stays.
If cleanup fails, the Console confirms the new invitation and shows both rows so the owner can remove the expired one.
The old link remains unusable.

Use the organization switcher below the BoxLite name to change organizations.
Bookmark **Members** at `/dashboard/settings?tab=member`. Older `/dashboard/members` links redirect there.

## Accepting an invitation opens the organization

Opening an email invitation link automatically accepts it after sign-in with the
invited email address. The console preserves the link through sign-in and makes
one acceptance request per visit, including under React effect replay. Expired,
cancelled, or mismatched invitations show an error and keep the current organization.

Email links are the only console entry for accepting invitations; there is no
personal invitation list or pending-count badge. Successful acceptance refreshes
the organization list, switches to the joined organization, and opens its Members tab.
Existing emailed URLs remain valid. Opening `/dashboard/user/invitations` without
an invitation ID redirects to the current organization's Members tab without accepting anything.

The previous organization stays selected until membership validation succeeds.
**Retry switch** checks membership without repeating acceptance.

Email verification offers the same recovery. Opening Billing after successful verification replaces the spent link in browser history.
Leaving either page prevents a late response from switching organizations or redirecting your next task.

## Organization selection persists for the session

The organization switcher saves the selection in
`sessionStorage` for the authenticated user. Reload and token renewal restore it,
and explicit logout clears it.

A new login does not treat the legacy `localStorage`
ID as a confirmed selection. See [Organization context](#organization-context).

## New-user onboarding

An owner whose organization has no Boxes lands on Quickstart, and the Boxes page forwards
there whenever the organization has none. On entry, owners see a dialog with a one-time
welcome and an optional use case.

Owners can skip Welcome. Verified owners without a card or available funds
can redeem a code there without starting a trial. A positive available
balance keeps the card prompt from returning.

[Onboarding](onboarding.md) describes the dedicated Quickstart page, public image templates,
server-backed prompt drafts, completion state, and deployment requirements.

## Box limits refresh without interrupting creation

Selecting an organization preloads its effective per-Box limits through the
organization detail API. The create dialog shares that query, refreshes on
opening and every 10 seconds while open in the foreground, and shows updated
Custom maxima without resetting the form. A named preset is recalculated from
its original size when limits change; Custom only reduces values that exceed a
confirmed limit. Subscription mutations invalidate the affected organization's
detail query without waiting for that refresh.

The query overrides the global five-minute freshness and previous-query
placeholder defaults, uses a 10-second request timeout, and passes cancellation
to Axios. Its key includes the organization ID and stored quota tuple so a new
organization or administrator quota edit cannot inherit unrelated limits.
Queries never replace membership DTOs or their per-user default flags.

Creation remains available while limits load. Until the first result, selected
resources reach server validation unchanged. Later refreshes keep confirmed
values; failures show a quiet inline notice. Normal background refreshes show
no toast or loading lock. The API's three-hour grant cache still applies, followed
by up to one polling interval and request latency before an open dialog updates.
See [Cloud sandbox sizes](../../docs/guides/resource-limits.md#cloud-sandbox-sizes).

## Domains

If the custom domain list is unavailable or malformed, retry the read in Custom Domains.
A confirmed deletion removes that hostname even if the next refresh fails.

If the service returns an invalid response to a change, use **Check status**
to read the domain list before trying another change. If that read fails,
check again to refresh the list without repeating the change.

Only a fresh lookup after the response can confirm the change.
The lookup accepts a trailing dot on the hostname.

**Domains** is a primary navigation page alongside Images and Volumes. It lists
the selected organization's full hostnames and Box/port, App, or unbound targets.
The filter matches hostnames and target names/IDs.

Request domain lives in the resource toolbar, and each row can copy its full
hostname with explicit clipboard feedback. Empty, filtered-empty, permission
and load-error states are distinct.

Associated with links Box targets to their details page and displays the App and
environment for App targets. Unbound targets show —.
The page and request dialog use the shared Console buttons and surfaces.

Use **Request domain** to enter a short name and reserve the full hostname shown
in the dialog. For an App, open the
environment's **Domains** tab and choose **Bind domain**. Unbinding retains
ownership and keeps the name in the organization's allowance.

The request dialog explains reservation versus binding; the list has no separate
connection-help footer. Successful requests clear filtering and show a reservation confirmation.
Late results from a previous organization invalidate that organization's cache
without showing a success notification in the current organization.

The **Managed domain** tab lists platform hostnames and the organization's allowance.
Organizations without an active subscription cannot request managed names.

Starter and Starter (legacy) each allow one, and Team allows five.
App preview URLs and custom domains do not count toward this limit.
A downgrade keeps existing names and blocks new ones until there is space.

Choose the trash icon and **Confirm deletion** to stop routing and release the
name for anyone to claim. **Keep domain** cancels the operation. Deleting a
name leaves the Box, App and port settings intact.

A bound name requires write
access to its target. Either App or Box write access suffices for an unbound name.

**Custom domain** requires App or Box write access. The API returns a separate
limit of ten for Team and higher plans and zero for other plans. Drafts count
toward this limit.

Replaced configurations remain visible and free their slots.
At capacity, open an existing draft to finish setup. Deleting a bound custom
domain requires write access to its target.

Both tabs use underline navigation and the same Domain, Target type, Associated with, Port and Actions columns.
In both tabs, **Actions** places the trash icon to the right of Copy when you have permission to delete the domain.
Select the trash icon to review the hostname, then choose **Keep domain** or **Confirm deletion**.

Select a custom hostname to view DNS/HTTPS status, retry configuration or delete it.
If a hostname appears twice, **Replaced** marks the old configuration. Deleting that row leaves the current binding and DNS records in place.

Bind and unbind Box targets through the CLI or SDK.

Deploy Commerce with `plan.rank` before the API. Deploy the API returning
domain `kind` and both lists' `used`, `limit` and `remaining` before this dashboard version.

**Get DNS configuration** creates or resumes a draft and automatically continues preparation until all three records are available.
The DNS dialog uses the creation response while Dashboard refreshes the organization's quota in the background.

```mermaid
sequenceDiagram
    Dashboard->>API: POST custom-domains
    API-->>Dashboard: Created or resumed draft
    Dashboard->>Dashboard: Show draft in DNS dialog
    Dashboard->>API: GET custom-domains
    API-->>Dashboard: Domains, used, limit and remaining
    Dashboard->>Dashboard: Refresh quota counter
```

Preparation errors require explicit retry; reopening an incomplete draft does not resume preparation automatically.
**Configured, verify** checks DNS explicitly; successful confirmation closes the dialog, while failed checks retain records and errors.

The API task continues confirmed HTTPS setup. The page reads incomplete setup status every minute while visible;
DNS dialogs and pending actions pause these reads.

Opening confirmed details reads status without advancing setup.

An incomplete confirmed setup with an error offers **Retry**, which sends one advance request and respects server backoff.

**Ready** means setup is complete with an eligible plan. **Setup completed** indicates completion without confirmed eligibility.
Neither label implies a bound Box port.

Downgrade below Team and subscription expiry both pause verification, binding and routing.
Viewing and confirmed deletion remain available.
See the [customer-domain guide](../../docs/concepts/networking.md#bring-your-own-domain) for DNS configuration and ownership transfer.

Run `make test:apps:dashboard` for page/client tests and
`make build:apps:dashboard` for the production build and type check.

## Sidebar billing summary

Open **Organization → Billing** in the sidebar or the narrow-screen drawer.
Owners see the remaining amount on that same row. Focus or hover over the row to inspect the funding source.

- Owners see plan allowance while funded. A null allowance displays Unlimited.
- An exhausted or canceled plan falls back to the wallet. Overdrawn wallets take priority.
- The tooltip includes the percentage used for a finite active allowance. Warnings distinguish depleted and overdrawn balances.
- Members and organizations without billing configuration see the Billing link alone. The amount stays hidden during loading or after a failed request.

The summary reads `GET /organization/:id/wallet` (`ongoingBalanceCents`,
`automaticTopUp`) and `GET /organization/:id/plan` (`planName`, `status`,
`includedQuotaCents`, `quotaRemainingCents`). An empty plan response indicates no subscription.

Both queries require owner membership and use the selected organization.
When you switch organizations, the row hides the previous balance until both reads finish.

Use `/dashboard/boxes?preview=new-user` for an unsubscribed new account with no wallet
balance, card or Boxes, and an eligible plan trial. `?preview=new-user-unfunded` is the
same account without a trial.

These billing fixtures persist through navigation and reloads in the same tab. Open a new
tab, or a URL with another `preview` value, to switch fixtures.

## Billing usage and cost

Owners with a plan see **Subscription** at the top of **Billing → Usage**.
For a plan with $250 included and $62.50 spent, **Credit Remaining**
shows $187.50 and **Credit used** shows $62.50. Unused credit expires at the
end of each cycle. Unlimited plans show **Unlimited** and omit the credit meter.

**Credit cost** appears above **Usage & Cost** so owners see consumed credit
before the per-Box estimates. **Chart** plots credit use by source for the last
30 days. Plan uses the theme's primary color, matching the selected plan in
Billing. Grant stays cyan and Purchase stays gray in both themes. Shading
fades toward zero. Overlapping fills preserve each source's daily amount.
Use the left and right arrow keys on the chart to inspect a day. **List** loads
the last 24 hours and shows each hour's amounts.

| Source | Credit used | Field in `GET /organization/:id/usage/series` (cents) |
| --- | --- | --- |
| Plan | Subscription allowance | `creditFromSubscription` |
| Grant | Grants and coupons | `creditFromGrant` |
| Purchase | Purchased credit | `creditFromPurchase` |

The total sums these three sources over the selected period. For example,
$1.00 of plan credit, $0.60 of grants and $1.50 of purchased credit total $3.10.
Outstanding debt is excluded. Switching organizations clears the previous
organization's figures while the next request loads. The billing service must
supply all three fields, including zeros, for the breakdown to load.

The owner’s **Usage & Cost** card labels per-Box costs as estimates at list price.
It reads resource usage from `GET /organizations/:id/usage/boxes`
(capped at 92 days, paginated and ordered by CPU usage descending) and estimates
list-price costs client-side using Commerce's published `GET /usage-prices` rates.
If list prices are unavailable, the card still renders archived resource hours and
Box totals.

Usage appears after a Box stops or its usage period rolls over at 24 hours.
List-price estimates can differ from
the amount Commerce settled for the same period. Commerce rounds cumulative
charges for each resource to cents.

For example, $0.0042 of CPU and $0.0024
of memory add up to an estimate of $0.0066. Starting from zero, each rounds
to zero cents, so a $20.00 wallet can still show $20.00. Further usage counts
toward each resource's cumulative charge.

In mock mode, `src/mocks/usage-handlers.ts` serves the endpoint.

In the local mock preview, use `?preview=balance-subscription` for subscription-only,
`?preview=balance-wallet` for wallet-only, or `?preview=balance-wallet-fallback`
for an exhausted plan with wallet funding. Use `?preview=balance-empty` for exhausted wallet and
plan allowance, or `?preview=balance-error` for a failed wallet read. These fixtures
and the Billing row use the existing endpoints.

Run `make test:apps:dashboard FILTER=UsageCostCard` from the repository root to
check pricing, missing rates, the date limit and owner access. Keep the component
import with the other imports. Vitest runs `vi.hoisted` before loading the component
so the mock factories can share the same query spies and role.

## Console surfaces

The [BoxLite homepage](https://boxlite.ai/) supplies the palette. Keep both themes in `src/index.css` aligned with these colors.

| Role | Light | Dark |
| --- | --- | --- |
| Page | `#ffffff` | `#081725` |
| Panel | `#ffffff` | `#112739` |
| Raised | `#eff7fa` | `#183145` |
| Ink | `#0d3042` | `#f0f6fa` |
| Action | `#005a77` | `#98e2fc` |
| Divider | `#cddde5` | `#2c4457` |

Status colors accompany text labels. Keep the search field and menu surfaces readable against the page.

For opt-in empty mock fixtures, see the desktop review section below.

## Desktop review: code surfaces, payment identity and empty resources

Saved payment methods use an explicit allowlist of locally bundled brand SVGs in
`src/assets/payment-brands` (license and pinned source included); unknown brands
retain an accessible generic card icon. Amounts, expiry validation and default-card
selection are unchanged.

Quickstart code wrappers use `quickstart-code-surface`: a visible neutral outline
and a separate code surface in each theme. This is local to Quickstart; copy values
and code whitespace remain unchanged. Console templates scroll with the page.
The selected template panel keeps its content height, and sticky positioning is
only enabled on desktop windows at least 800px high; shorter windows use normal flow.

Resource lists share `ResourceEmptyState`: a neutral thin-line icon in a 48px slot, shared
heading, body copy below it, then optional secondary guide links. Creation stays
in the page toolbar under its existing permission guard. Images directs users to
Boxes; billing records have no creation CTA. Search misses, loading and errors
remain separate states. Quotas and other task-specific content above the list can
change its absolute vertical position without changing the empty-state anatomy.

For local mock review, `localStorage['desktop-review-empty'] = '1'` empties Boxes,
Images, Registries, Volumes, Domains, billing documents, credit activity and cost
series. API Keys are already empty by default. An empty Boxes list forwards to
Quickstart, so it has no empty state to inspect. Use the separate
`desktop-review-empty-members = '1'` only to inspect an unavailable membership list:
this also removes the mock user's membership and correctly hides owner actions.
Reset the two `desktop-review-empty*` values to `'0'` and reload for normal fixtures.

The shared resource module provides consumed empty-state, status, and filter primitives. Regression checks cover optional guidance, accessible status labels, empty/loading credit history, both money-history retry paths, volume filter recovery, clipboard failures and the exact-name deletion guard.

Box rows pair a shaded cube with status text. Images use stacked layers. Quickstart and payment logos keep their brand assets.

The image summary shows `Custom images used / limit · Total image size bytes` for organization-owned images, excluding curated images.
Total size sums declared ready-version sizes and can differ from physical storage and billed usage.
Only the count changes color near quota, and individual rows retain size and limit guidance.

Box inbound state means the proxy tunnel gate, not organization scope: disabled rejects tunnel traffic; enabled applies the public/private tunnel policy. Private tunnels accept a valid access token or organization authentication. Do not describe disabled as organization-only. Detail switches reserve space for their expanded hit targets, and outbound values may wrap.

Desktop visual comparisons and reproduction steps: [screenshot gallery](../../docs/contributing/investigations/assets/desktop-dashboard-review/README.md).

Most resource headers leave 16px before the next section. Shared filters have a visible border and an accessible name.

On phones, filters fill the row and use 16px input text in a 44px field. From 768px, they use a 290px by 38px field.

Usage on Images and Domains wraps as needed. Private registries supports local filtering by host, prefix and username, with a clear action.

Billing pagers retain Previous on a failed later page with unknown totals. Cached Images refresh failures identify the retained rows as previously loaded data. Unknown invoice statuses preserve the upstream text. See [Create Box sizing](#create-box-sizing) for pricing and short-screen behavior.

### Sign in to BoxLite

Fresh visits and expired sessions start hosted sign-in directly.
The registration form shows the Terms of Service and Privacy Policy when required.

Reopening the Console in the same tab after signing out goes directly to the
provider with `prompt=login`. Back and Cancel discard the destination but keep
that login requirement until sign-in succeeds.

Only a sign-in error shows the recovery card, which is up to 400px wide.
A decorative Scout sits above the heading. The card shows the error and
offers **Sign in** or **Use another account**.

## Console navigation

The `/docs` and `/slack` shortcuts open the documentation and community in
the current tab. Each replaces the shortcut in browser history with its fixed
destination, so Back returns to the referring page.

At 1024px wide and above, the sidebar opens by default at any window height.
In short windows, the links scroll independently while the sidebar toggle and profile stay visible.
Scroll to the last link, hide the sidebar and reopen it. The link stays in view because the
profile keeps its space below the links while its button moves to the top bar.

Choose **Hide sidebar** to make room for a table or editor. **Show sidebar** restores the same links.
The browser remembers your desktop choice across reloads when local storage is available.

The toggle stays in place while the sidebar, top bar and page move together over 190 ms.
Select it again during the transition to reverse direction. With reduced motion enabled the layout changes immediately.

The Box list adjusts its columns to the available width as the sidebar moves. The terminal below the list follows the same width.

Below 1024px, **Show sidebar** opens a left drawer over the page.
Choosing a destination or widening the window to desktop size closes it.
Opening the drawer preserves your desktop preference.

| Destination | Contents |
| --- | --- |
| Boxes | Inventory and Quickstart for an empty organization |
| Resources | Checkpoints, Images with its Private registries tab, Volumes, Domains and Secrets |
| Applications | CI and Applet |
| Developers | API Keys, and Webhooks for owners when enabled |
| Organization | Billing, Settings when an organization is selected, and Audit with read permission |

Groups follow the task: product resources first, then tools for building integrations, then organization administration.

Use Tab and Shift+Tab to move between links. Escape closes the drawer and returns focus to **Show sidebar**.
The current destination has a leading mark and a tinted background, including on nested pages.
Hovering another link leaves that mark in place. Keyboard focus appears inside the row so
the scroll area cannot clip it.

The sidebar and drawer share 18px icons, body labels and meta headings. Desktop links have a
36px minimum height with a mouse. Drawer links, the drawer close button and touch rows use 44px targets.

Box, Image and App pages start with a link back to their list, so Command-click or Ctrl-click opens the list in a new tab.
If an app cannot be loaded, the page shows the ID from the address.

Use **Boxes** to return to the list. When the sidebar is closed, the BoxLite logo opens the list.

The header and loading screen pair the 32px Scout symbol with the [official SVG wordmark](../../assets/logo/README.md#choosing-a-size).
The organization has its own row below the wordmark, outside the home link.

With one organization, tap its name, hover over it or focus it with Tab to see the full name and ID.
With multiple organizations, open the switcher for full names and IDs.

The check marks the current organization.
**Default** identifies the account default, which can differ from the current selection.
Use the arrow keys to move between choices and Escape to return to the switcher.

Open the profile menu for [Privacy](#product-analytics-preferences), theme options, the search shortcut,
Agent accounts when enabled, Quickstart, Docs, Discord, account switching and sign out.
Use the arrow keys to move through the menu, then press Enter to choose System, Light or Dark.

The lock identifies Secrets and the key identifies API Keys.
An empty first page with no next page means the organization has no secrets. An empty later page describes only that page.

The decorative 28px avatar displays initials while loading and after failure. Missing name and email use a fallback icon.
Issuer, subject and URL identify each image to keep late events isolated.

Dashboard sets `--app-banner-height` for announcements. The workspace and sidebar share the dynamic viewport height (`100dvh`) minus that banner so they follow the mobile browser toolbar.
Subtracting `--app-header-height` gives routes their available `--app-content-height`.

The expanded sidebar consumes zero header height.
The dedicated terminal keeps a 640px minimum for a running Box, so the page scrolls when less space is available.

Preserve `min-w-0` on route content so tables scroll within their own space.

## Resource screen visual rules

List view exposes the Boxes table. Card view exposes the Box cards region.
Checks locate the visible collection and the Box details panel by accessible name.

Empty lists hide headers and paging unless a filter or later page explains the absence.
Boxes and TanStack tables share ResourcePagination, with totals and fetching controlled by the caller.
A later empty page retains Previous, while a single page hides the arrows.

Open Images from **Resources**. Quota metadata uses 12px type.
Template columns use a 240px minimum, and short Quickstart code blocks expand naturally.

## Measured visual rules

These rules came out of a full crawl of the console. Each has a check that keeps it true.

```
 rule                         kept true by
 ───────────────────────────  ───────────────────────────────────────────────
 six interface sizes          src/design-language.test.ts   (stock sizes and arbitrary values)
 text contrast 4.5:1          scripts/ui-audit  ──► axe-core color-contrast
 24px hit targets             scripts/ui-audit  ──► axe-core target-size
 no sideways page scroll      scripts/ui-audit  ──► page-hscroll at 390px and 320px
 whole-pixel rows             scripts/ui-audit  ──► subpixel
 one line per shared edge     scripts/ui-audit  ──► double-edge
```

**Type scale.** Text uses `text-label`, `text-meta`, `text-body`, `text-em`, `text-section` or
`text-page`. Tailwind's stock sizes (`text-sm`, `text-xs`, …) and arbitrary `text-[Npx]` sizes are
not allowed; the ratchet test counts both. Display numerals have dedicated styles. Line heights in the scale are whole pixels (page 32px,
body 20px, meta 18px): a ratio such as 1.15 made the title 32.2px tall and blurred every 1px rule
below it.

**Contrast.** Enabled text reaches 4.5:1 on its surface in both themes.

| Token or surface | Rule |
| --- | --- |
| `--muted-foreground` (light) | Check text against both `--card` and `--accent` in the website palette |
| `--brand-foreground` | White on deep teal in light mode and dark ink on cyan in dark mode |
| `--destructive-solid` | Fill for buttons with white text, 4.67:1 in both themes. `--destructive` stays for text and tints |
| Code blocks | `readableCodeTheme` in `src/lib/readable-code-theme.ts` moves each Prism token colour to the closest value that passes |
| Terminal | All terminals use Console colors for the prompt, cursor, selection and dim text. Programs can supply their own colors. |

A row that is busy is not dimmed: opacity pulled its text under 4.5:1. The status cell shows the
spinner.

**Hit targets.** A control is at least 24px in each direction. Small glyph buttons (copy, close)
keep their glyph size and get a 24px box. Links inside a sentence are exempt.

**Dialogs.** At viewport heights of 480px or less, scroll the whole dialog to reach its actions.
On taller screens, forms such as **New Box** keep the footer visible while the fields scroll.
Dialogs with extra settings, such as GitHub sign-in, scroll when their content outgrows the available space.

**Phone widths.** A list that cannot fit keeps its columns with a `min-w` and scrolls sideways
inside its own box; the page never scrolls sideways. Volumes, Images, Private registries and API
keys do this. Hostnames and names truncate with a `title`; they do not break mid-word.

**Segmented controls.** Each segment carries a full border and overlaps its left neighbour by one
pixel, so shared edges are one line. Compact choices mark selection with a neutral fill and stronger label.
Page tabs use a persistent underline and semantic icons.

**Wording.** Buttons, headers, tabs, dialog titles and labels use sentence case, with product
nouns capitalised (Box, Volume, Checkpoint, API key). A dialog's title is the label of the button
that opens it: New Box, New Volume, New Checkpoint, New API key. Units are vCPU, GiB and MiB. A
destructive confirmation names its object, for example `Delete “web-api”?`.

**Copy actions.** Every copy goes through `copyToClipboard` (`src/lib/copy-text.ts`) or the
`useCopyToClipboard` hook, and shows success only when the write happened.

**Page titles.** Each page calls `usePageTitle`, so the tab reads `Volumes · BoxLite`.

**Focus.** `src/index.css` gives every focusable element a 2px ring-coloured outline by default.
Components that draw their own indicator still do; unifying those is not done yet.

To re-measure, see [`scripts/ui-audit/README.md`](./scripts/ui-audit/README.md). The crawl needs a
local Chrome and the mock preview, so it is a manual check and not part of `make test`.

## GitHub CI dashboard and browser connect

Choose **CI** under **Applications** in the sidebar. CI keeps its route tabs on desktop and mobile.

**Runners** (`/dashboard/ci`) lists JIT Boxes using the same organization access as Box reads.
Each row shows status, vCPU, memory, disk capacity, image and a link to the Box.
A state-accented cube accompanies status text and appears in the empty view.

The first socket event opens a fixed window. Later events in the window share the same refresh.

```text
First event → wait 500 ms → refresh or join an ongoing poll
                              │
More changes during the read → read settles → wait 500 ms → refresh once
```

Other cached pages for the organization become stale and refresh when opened.
Leaving the panel cancels its timer and aborts reads that have no other subscribers.

If a socket refresh is pending, the panel marks the organization's runner data stale.
Reopening Runners then refreshes the list immediately, even within ten seconds of the last read.

Transitions poll every three seconds, with a five-second fallback for socket loss or errors.
Journal-only capacity changes refresh every ten seconds.

The 380×36px search field accepts up to 128 characters and matches literal substrings across pages without case sensitivity.
Edits reset pagination and keep the organization capacity summary visible. Clear the field to restore all runners.

Capacity appears beside the Runners filter as `CI slots used / limit`, using Images'
compact monospace usage-summary styling with decorative quota ticks and no surrounding panel.
**Edit limit** opens a centered modal for owners.
It shows occupied scheduler slots against the effective shared limit; reservations
and workers awaiting Box cleanup count, even before a Box row exists. Confirmed
Box absence releases a slot even if GitHub runner cleanup remains pending.
Zero displays Paused, unlimited capacity has no percentage, and lowering the limit
below current usage preserves the actual count without terminating existing jobs.
Leave the maximum blank to inherit Commerce, or use zero to pause new workers.
Other Boxes consume the same commercial account allowance. Repository limits are
not exposed. GitHub owns job logs; use existing Box tools for worker inspection.

On **GitHub connections** (`/dashboard/ci/connects`), owners can connect a personal account or organization.
Choose **Update** beside the trash control to edit private repository access for a verified connection.
Changing the GitHub account requires authorization.

A policy change refreshes the listener catalog.
Delivered jobs continue, and the original cleanup remains available.
BoxLite may retire workers awaiting JIT configuration under the new policy.

The App enables authorized public repositories by default.
Select **Allow private repositories** to include installed private repositories. The checkbox starts unchecked.

For organization accounts, BoxLite creates or synchronizes the dedicated GitHub runner group automatically.
The inventory wake handles this in the background, so users can skip configuring the group in GitHub.
Provisioning continues until BoxLite verifies remote policy and repository membership.

After a GitHub failure, BoxLite retries with the saved policy.
Failed API saves retain the dialog and checkbox.
Successful saves refresh only the original organization.

Deleting a connection requires confirmation and waits for the server before removing
the row. It stops new admissions, cancels stored unfinished authorizations for that
matching CI App plus every unfinished browser grant in this BoxLite organization, and preserves running-worker cleanup and the shared capacity setting.
A new verified connection can reconnect later. Switching BoxLite organizations
does not redirect an in-flight delete. Legacy Organization `?tab=ci` links and
successful browser authorization lead to GitHub connections. `start:mock` includes synthetic
JIT Boxes and deletable connections for local presentation checks.
Neither CI page has a manual Refresh control. The GitHub connections tab fetches on entry and after
successful additions/updates/deletions; it does not poll the connection list.

**How to run a job** follows the stable CI page description as an underlined button that opens
the guide sheet; it wraps below the description on narrow screens. Each Runners empty state
uses a single title, concise explanation and at most one primary action.

When the unfiltered runner list is empty, BoxLite checks GitHub connections for account owners.
If that check fails, choose **Retry connections**. Other members see a prompt to
ask an owner to confirm access.

Once the check succeeds and Hosted CI is available, the page shows a workflow
example and prompts owners to connect GitHub if needed. The guide includes the
complete test workflow and troubleshooting.

A successful browser connection offers the same guide for the current BoxLite
organization. The success entry survives removal of the authorization route
parameter and clears when a new attempt starts, the organization changes, or a
connection is successfully deleted. Failed deletion preserves the existing
completion guidance.

The callback guide uses the confirmed connection result without requiring
dashboard organization context.

The guide shows a compact organization context and an example workflow diff:
replace `runs-on: ubuntu-latest` with `runs-on: boxlite` on the intended job.
The filename and job name are labeled as examples. The copy action copies only
`runs-on: boxlite`, never the diff or placeholder steps. No BoxLite API key is
needed; existing workflow triggers remain unchanged.

**Try a test workflow** optionally expands a complete manual test with default-branch
instructions. **Troubleshooting** explains queueing, trigger and execution problems,
and links to GitHub connections for repository authorization or Runners for capacity.
The guide has no repository selector or duplicate authorization inventory.
Connection errors stay local and do not block reading or copying the configuration.
Copying does not dispatch a job; results and logs remain in GitHub Actions.

In `start:mock`, open the workflow guide next to the CI page description. Use GitHub connections
to inspect the installed repositories and private repository policy.
The empty Runners page checks the connections visible to the owner.

- Without a connection, **Set up GitHub** opens **GitHub connections** in a new tab and preserves the guide.
- With connections, **No active runners** includes a collapsible **Configure a workflow** section. Repository checks still apply.

The empty inventory shows the same copyable runner diff as the side sheet.
Owners without a connection can open GitHub connections beside the diff.
See [inline setup](docs/ci-inline-setup/README.md).

Loading, permission uncertainty, members without owner access, failed reads
(including failed refreshes of cached empty data), and disabled CI have distinct
messages. They never imply that GitHub is connected or disconnected.
The header guide remains available for reading in every state.

Use `/dashboard/ci?preview=ci-disconnected` for an unconnected account,
`?preview=ci-connected` for a connected account without active runners,
`?preview=ci-unknown` for a failed connection lookup, and `?preview=ci-loading`
for an eight-second lookup. `?preview=ci-empty` also represents no connections.
The selected fixture persists per tab across navigation. Use `?preview=ci-default`
to restore the populated demo. These fixtures do not execute GitHub Actions.

Connect GitHub starts dedicated identity OAuth immediately. While requesting the
authorization URL, the existing button shows its loading state without adding a
temporary Cancel beside it. Failures release the button for retry, and browser
restoration invalidates late start results. After login, the
normal CI page opens an account dialog using shared AsciiButton, form dialogs and thin-line
icons. OAuth-visible personal/owner choices show **Install**, **Connect**, or a
green Check for an existing connection. The GitHub connections table contains only
connections and has no redundant Status column. Switch account is clickable text
beside Signed in as; it cancels the unfinished grant and forces GitHub's account
picker. Committed connections remain intact. Closing, Escape, Back and browser
restoration keep the UI usable and ignore obsolete asynchronous results.

Install sends the verified selected account ID and type to GitHub's account-specific
permissions page, avoiding another account/organization picker. GitHub still asks
for installation permissions and repository selection. Resume retains the selected
target and fresh installation state; completion independently rechecks ownership,
the installed account and matching CI App. Existing installations bind directly.
The browser allows only the fixed GitHub installation routes and validates target
ID/type, attempt-bound state and query uniqueness before redirecting.

Missing organization? explains organization OAuth approval and SSO prerequisites;
an installed CI App alone does not guarantee visibility. Review GitHub access,
then reconnect. Provider errors never imply an organization is uninstalled.
The API uses separate `CI_GITHUB_OAUTH_CLIENT_ID` and
`CI_GITHUB_OAUTH_CLIENT_SECRET` configuration for identity, requesting only
`read:user read:org`. Personal/Organization CI Apps supply runner permissions.
The BoxLite login stays unchanged when choosing another GitHub identity.

Only attempt ID, original BoxLite organization and expiry enter session storage.
The bootstrap strips callback code/state before app and telemetry modules load.
Code exchange runs once under StrictMode; authenticated resume supports reload
without exchanging the code again. Installation state, selected App/account and
user tokens stay on the API. The setup callback is verified before auto-binding.
Sessions can connect several owned accounts within the same original five-minute
window. Close/Switch cancels unfinished authorization; connected rows remain.

Run `make test:apps:dashboard` and `make build:apps:dashboard` from the repository
root. Local DOM/HTTP tests do not replace a real App connect and workflow run on
the deployed API and Dashboard.

Capacity design and verification plan: [Runners capacity meter](../../docs/contributing/investigations/2026-11-06-ci-capacity-meter.md).

```mermaid
sequenceDiagram
    actor U as Account owner
    participant D as Dashboard
    participant A as BoxLite API
    participant P as PostgreSQL
    participant G as Identity OAuth App
    participant C as Selected CI GitHub App
    U->>D: Connect GitHub account and private-repository policy
    D->>A: Authenticated web start under original account
    A->>P: Store actor, App, state hash and encrypted verifier
    A-->>D: Fixed authorize URL with S256 challenge
    D->>G: Authorize in browser
    G-->>D: Fixed callback with code and state
    D->>D: Scrub URL before app and telemetry load
    D->>A: Complete under original BoxLite account
    A->>P: Validate state and atomically claim once, erase verifier
    A->>G: Exchange code with verifier and OAuth Client Secret
    A->>G: Read OAuth-visible owner memberships
    D->>A: Select owned account
    A->>C: Verify installation with the corresponding App JWT
    A->>P: Recheck owner and commit binding, default quota and wake
    A-->>D: Connected with durable Listener setup state
    Note over D,A: Browser metadata never grants binding authority
```

Browser connect recovery keeps routing metadata after an ambiguous network failure.
**Retry authorization status** reads the existing grant without exchanging the OAuth code again.
A late response can clear only its own attempt.

| When you choose **Back to GitHub connections** | What happens |
| --- | --- |
| During initial verification | Leaving in the same tab requests cancellation. |
| After a verification failure or during a status retry | The tab keeps the unfinished attempt so you can recover it. |
| In a new tab | The original tab keeps the grant. |

If browser storage cannot select the original BoxLite organization, the callback retains the result and offers a retry.
If cancellation fails in GitHub connections, **Discard local authorization** warns that the server grant may remain active until expiry.

A recovered pending connection checks authorization status once per second until
GitHub completes it or the browser grant expires. Closing the dialog or switching
organizations stops those checks. A failed status request pauses polling and offers
**Retry authorization status** without repeating the OAuth code exchange.

CI tabs expose their corresponding tab panels to assistive technology. A failed
later Runners page keeps Previous available so the user can return to loaded rows.

### CI repository access

Expand an installed account in Connect GitHub, or a connected row in GitHub connections,
to view repositories authorized for its original Personal or Org App. Lists load
one page on demand and show both Public and Private repositories, independently
of CI eligibility. The Update dialog shows only the installed repository total,
including zero, using the API total across all pages. Repository names and pagination
remain in the expandable account row. Update and expanded rows offer **Install app for repos**, opening
the existing installation configuration in GitHub. For example, add `acme/api`
there, return to BoxLite, and the account refreshes to page one without deleting
its connection or discarding an unsaved Private checkbox. Ordinary focus does
not poll repository lists. Errors retain Retry and the settings link; a failed
later page retains Previous. CI URLs and OAuth callback routes remain unchanged.

## Interface typography

Use the shared sans role for interface text and Commit Mono for identifiers and commands.
Headings and controls use Manrope with Inter as fallback.

See [font provenance and licenses](./public/fonts/README.md) for the self-hosted assets.
The terminal loads its own typeface.

Desktop mock comparisons: [list before](../../docs/contributing/investigations/assets/console-typography/main-boxes-light.png), [list after](../../docs/contributing/investigations/assets/console-typography/topic01-boxes-light.png), [Quickstart before](../../docs/contributing/investigations/assets/console-typography/main-quickstart-light.png), [Quickstart after](../../docs/contributing/investigations/assets/console-typography/topic01-quickstart-light.png), and [dark Quickstart](../../docs/contributing/investigations/assets/console-typography/topic01-quickstart-dark.png). These 1440 × 900 screenshots isolate typography and code surfaces against main `ed367805d`; navigation and resource workflows are separate changes.

## Tabs and selection feedback

Press Tab at the start of the Console and activate **Skip to content** to move focus past the sidebar.
The current tab, filters and URL stay in place. On narrow screens, Box navigation keeps all permitted labels visible and hides the icons.

Content tabs use a persistent underline. Compact choices, such as theme and chart/list mode, use a selected surface. Hover previews interaction without replacing selected feedback. Navigation links preserve route semantics; in-page tabs retain tab/panel keyboard behavior. Icon effects respect reduced motion. Billing, Organization and Quickstart use the same choice rules.

Desktop mock evidence: [previous tabs](../../docs/contributing/investigations/assets/console-tabs/topic02-tabs-before-light.png), [updated light tabs](../../docs/contributing/investigations/assets/console-tabs/topic02-tabs-light.png), and [updated dark tabs](../../docs/contributing/investigations/assets/console-tabs/topic02-tabs-dark.png). The comparison isolates this change against the sidebar parent; both versions already use Inter and Commit Mono. Billing tabs retain arrow-key navigation and their associated panels.

## Finding resources and reading quotas

API keys use the shared list filter and match names case-insensitively after trimming whitespace. The result count reflects visible keys; a filter miss offers Clear filter while the first-use state retains creation guidance. Revocation still targets the selected key by user, name and organization.

Domains reserves a column for **Request domain** and places quota details below it. Decorative ticks appear only for known, finite limits.
See [Finding and opening Boxes](#finding-and-opening-boxes) for search and layout controls.

Desktop mock comparisons: [API keys before](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-keys-before.png), [after](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-keys-after.png), [filtered](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-keys-filtered.png); [Domains before](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-domains-before.png) and [after](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-domains-after.png); [Boxes before](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-boxes-before.png) and [after](../../docs/contributing/investigations/assets/console-resource-toolbar/toolbar-boxes-after.png). Both revisions use the same temporary synthetic fixtures (three keys, fourteen Boxes, one domain at its limit). These screenshots isolate toolbar changes against the navigation parent; fixture injection is not shipped.

## Resource icon state accents

Box and Volume icons show restrained lifecycle accents while retaining adjacent status text and existing action rules. Only transitional work animates; pending Volume work stays static. Domain accents mean a binding exists, not that DNS or the endpoint is healthy. Unknown states remain neutral. Decorative SVGs are hidden from assistive technology, and reduced-motion preferences disable their animations.

Desktop mock comparisons use the same built-in fixtures on the toolbar parent and this revision: [Boxes before](../../docs/contributing/investigations/assets/console-resource-icons/resource-icons-boxes-before.png) and [after](../../docs/contributing/investigations/assets/console-resource-icons/resource-icons-boxes-after.png); [Volumes before](../../docs/contributing/investigations/assets/console-resource-icons/resource-icons-volumes-before.png), [after](../../docs/contributing/investigations/assets/console-resource-icons/resource-icons-volumes-after.png), and [dark](../../docs/contributing/investigations/assets/console-resource-icons/resource-icons-volumes-dark.png). These static images illustrate state accents; transient motion is verified in the browser and suppressed under reduced motion.

## Resource row layout

Wide Box rows have separate Image, CPU and Memory columns. At a list width of 799px or less, the image moves below the Box name.
At 635px or less, CPU and Memory give way to status and actions.

Open the inspector to see or copy the Box ID.

Other resource rows start at 48px. API keys, Volumes and Domains group names with icons and use quiet row actions.
The Members table gives owners separate columns for invitation sender and expiry.

Checkpoints, Images, registries, Volumes, CI, Audit, API Keys and Wallet history adapt to the width available beside the sidebar.
Applet deployments, deployment steps, services, users and variables follow the same layout.

Below 980px, each record groups its identity, labeled fields and actions. Fields use two columns from 560px and a single column below that.

Use `record-head` on a grid header or `record-table` on a native table with column headers.
Place the identity first inside `record-row`. Label secondary cells with `data-field` and group commands in `record-actions`.

Keep one copy of each control so keyboard focus survives resizing.

In **CI → GitHub connections**, expand an account to see its installed repositories. Long names wrap beside the visibility label.
On compact screens, let both the spanning row and its cell fill the list so **Install app for repos** and the paging controls stay visible.

In **Applet → Logs**, select a message to see its details. Long tokens wrap on screen.
**Copy** keeps the timestamp, source and original message, including whitespace.

In **Applet → Deployments → Services**, press Enter or Space on a service name to show its process details.
**Restart** is a separate action for users with write access.

When a link opens an Applet section, keep its selected tab in view as the strip resizes.
Leave space for the keyboard focus ring inside each scrollable tab.
On narrow screens, Billing hides decorative tab icons so the labels and focus rings fit even with increased letter spacing.

Use arrow keys to move through an open action menu and Escape to return to its trigger.
While a modal menu or dialog hides the workspace, its background controls must also be unavailable to keyboard focus.
Canceling an Applet deletion returns focus to the menu button.

Applet menus and confirmations wrap long names and public URLs. On short screens the warning can scroll between the title
and the actions, keeping **Cancel** in reach. To enable **Delete environment**, type the exact name shown in the heading.

The SQL console wraps long identifiers in errors and preserves line breaks in the query editor.
When a schema change is rejected locally, earlier rows keep the label of the query that produced them.
Moving between database sections preserves edits without rerunning the statement.

**Query in SQL console** uses the current search text and runs once.
If another query is running, the new query waits. Editing the text cancels that automatic run.

**Run**, its keyboard shortcut and **Explain** wait for the current query to finish.
Within this dashboard tab, each App environment allows one restore at a time.
Confirming an expired backup refreshes the list without sending a restore request.

Environment creation requires a known branch source. Retry failed environment or stored secret lookups in place.

Switching environments clears the old database view.
Closing an environment or variable dialog protects newer drafts from late saves.

In local previews, the Applet view uses the requested `env` for the confirmation name.
The preview shares sample data across environments.

API Keys names the selected key in both the revoke button and the confirmation.
Choose **Cancel** to return to the filtered inventory without revoking the key.

Name copying reuses the clipboard hook: success appears after the write completes, failure leaves the name uncopied, and the action does not navigate the row.

Desktop mock evidence: [Boxes before](../../docs/contributing/investigations/assets/console-row-layout/rows-boxes-before.png), [after](../../docs/contributing/investigations/assets/console-row-layout/rows-boxes-after.png), [dark](../../docs/contributing/investigations/assets/console-row-layout/rows-boxes-dark.png); [Members before](../../docs/contributing/investigations/assets/console-row-layout/rows-members-before.png) and [after](../../docs/contributing/investigations/assets/console-row-layout/rows-members-after.png). Both revisions use the same built-in mock records; these screenshots isolate the row layout from the icon parent.

Image rows use full curated references with quieter registry/version context, shared identities and compact quota ticks beside exact custom-image counts; total image bytes remain separately visible. Registry rows follow the same identity and action treatment. Billing document and wallet transaction types use readable title case, with dates and amounts retaining monospace alignment; wallet statuses reuse the shared marker without changing their existing vocabulary. [Image list before](../../docs/contributing/investigations/assets/console-row-layout/rows-images-before.png) and [after](../../docs/contributing/investigations/assets/console-row-layout/rows-images-after.png).

### Resource request feedback

`LoadingStatus` announces the pending operation immediately and shows progress after 900 ms. Reduced motion keeps the indicator still.
Each waiting region cancels its timers on completion or unmount.

Keep real controls and eligible cached rows visible during refreshes.

Images and Private registries offer Retry on an initial failure. A failed refresh leaves the last successful rows and an inline recovery notice.

Keep transport details out of messages and disable local filters until data arrives.

The Boxes table keeps the sticky header and records in one scrolling region so horizontal scrolling cannot misalign columns.
The Members table stacks fields below 768px without replacing the focused row.

Boxes, Volumes, Domains, and API Keys use the same request-state distinction. First-request failures offer Retry instead of an empty inventory. Background refresh errors retain loaded records, and an active retry disables its recovery button. Domain permission messages remain separate from request failures.

Boxes filters query the server, so they remain editable after a failed request even when no inventory is cached. Changing a search can recover independently of Retry. Client-side inventory filters still wait for data.

On **Applet**, choose **Retry** if the first request fails. After a failed refresh, you can still use the last loaded list and retry.
If your search finds nothing, **Clear filter** restores the cached results without another request.

### Contextual documentation links

Feature guide links lead to the task named by their label, rather than the documentation landing page. Volumes opens the Cloud Volumes guide; image help and the template picker open Use your own image; SSH opens its Cloud connection guide. These destinations live in `constants/ExternalLinks.ts` so changes can be reviewed centrally.

API Key and Webhook empty states no longer advertise generic home-page links as setup instructions. The profile menu still offers the documentation home. Guide links use the shared colored, underlined treatment, keeping them distinct from secondary action buttons.

The source scan catches inline URLs and appended paths; it does not prove a destination's meaning or availability. When updating a guide, open the destination and check its content against the UI task.

### Inspecting image versions

Image details groups tags, versions, referencing Boxes and pin history below the image name. Choose **View SDK example** to see the image reference.
Curated images use their short reference and organization images use their start reference.

Select a version digest to inspect and copy its complete digest, original pull reference, first-seen timestamp and recorded upstream status.

A missing upstream digest describes the last check. Only runners that cached the version can still start it.
Other runners need an available version pinned under a new alias.

Pinning guidance belongs in the Pin a tag dialog. Pin/unpin permissions, OCI tag validation, API error feedback, and running Box behavior are unchanged. Referencing Boxes retain their detail links and status indicators. The page scrolls naturally instead of placing its tables in a second vertical scrolling region.

### Checkpoint controls and recovery

Checkpoint creation and Box restoration use the shared form dialog, field styles and footer actions. Source Box is a themed selector; eligibility filtering, fixed-source rechecks, permissions and organization-switch guards remain unchanged. Invalid names explain their accepted format without discarding the draft. Deletion requires the exact checkpoint name and retains the confirmation after a refusal.

Each checkpoint shows source links, explicit status markers and a disk-and-clock glyph. A failed source lookup leaves the source identifier visible; only a successful lookup can identify a deleted source. Empty filtered results offer Clear filter.

If capabilities or inventory fail to load, use **Retry** to repeat the failed requests. Refresh failures retain cached inventory, including a previously empty result. Recovery buttons are disabled during their own requests.

Capability-disabled feedback remains distinct from a request failure, and retains Retry capabilities if refreshing that cached result fails. Creating-state motion respects reduced motion; failed-status details remain available to keyboard users.

### CI runner capacity and recovery

If a refresh fails, confirmed permissions, capacity and deletions persist.
Open connection dialogs close. Retry the read before editing or deleting.

Runners show their status and resource allocation in pages of 25 rows. Server-side search stays editable after a failed request. Initial failures show a retry state; refresh failures retain cached rows, including a successful empty inventory.

Cached page counts remain available after a refresh failure, allowing navigation to another page. Paging stays locked during active requests; placeholder data does not provide a page count. Polling and socket invalidation remain active.

Owners edit the concurrency limit in a centered modal. Numeric text stays editable until submission validates it; zero pauses new jobs, and “Use account limit” clears the draft to inherit the account allowance. Cancellation discards the draft. Saving locks dismissal and duplicate submission, while failures keep the draft available for correction. Focus returns to Edit limit when the modal closes.

### CI GitHub connection management

The GitHub connections tab filters account names locally and uses the shared table, empty, loading and retry states. Refresh failures retain existing connections. Repository details expand within the account row, and policy updates use the themed checkbox and form dialog.

Failed updates retain the draft; pending mutations remain scoped to the original organization. The callback recovery screen keeps the same authorization and storage-recovery behavior with aligned typography and buttons.

Mock previews support `?preview=ci-empty` and `?preview=ci-repositories`; the latter includes enough repositories to exercise paging. These fixtures run only with dashboard mocking enabled and do not change production APIs.

The GitHub account picker keeps account names on their own full-width row below
the small-screen breakpoint; account type and actions follow on a second row.
Desktop rows retain aligned columns. Expanded repository details span both layouts.

### Terminal viewport controls

The Box page, Boxes inspector and Agent terminal share the same controls.

In an Agent conversation, the terminal fills the space below the task header. Connection status and a compact group of display controls sit below the output.
Switching between Chat and Terminal keeps the shell open while the Box stays awake.

Every terminal updates its colors in place when you change the Console theme.
It asks xterm to adjust low-contrast text toward a 4.5:1 ratio, so some program colors may look different.

On touchscreens, the buttons have 44px targets. At narrow widths the display controls wrap together and connection errors stay readable beside **Reconnect**.

The eraser clears the display and scrollback while keeping the current line and shell. The down arrow returns to the latest output.

On a phone, drag down to read earlier output or up to return to the prompt.
Scrolling and pinch zoom work with the keyboard open or closed.
Programs that use a separate screen or handle mouse input keep control of their own scrolling.

On a phone, tap the prompt or the keyboard icon after the terminal connects.
If you tapped while connecting, tap again once connected. Tap the keyboard icon to dismiss the keyboard.

Backspace and Return work when the keyboard sends a text edit without a key press.
After **Clear terminal**, the prompt stays visible while you wait for the shell to echo your next character.

At normal zoom, the terminal fits above the keyboard and returns to its previous size when the keyboard closes.
Pinching to zoom while typing keeps the terminal expanded. The browser controls zoom, and the terminal fits above the keyboard again at normal zoom.

Tap **Restore terminal** to dismiss the keyboard and return to the page. If you already hid the keyboard while maximized, it stays closed.

Keep the display gutters outside the element measured by xterm. Padding that element can push the last row beyond the frame.

Terminal text size uses the shared themed selector. Changing size refits the existing xterm instance without reconnecting or replacing its buffer. The terminal loads the configured monospace font before applying it; a failed font request keeps a usable fallback and the active shell.

**Maximize terminal** expands the current terminal in place. Covered controls become inert, and page scrolling returns when you restore or leave the terminal.

With a hardware keyboard, press Ctrl+Shift+F6 inside the terminal to focus Maximize or Restore, then Enter to activate it.
Focus returns to the terminal. Escape, Tab and F6 remain available to terminal applications.

### Stable Box detail views

Overview and Terminal share one Box header, lifecycle actions, SSH controls and tab position. The route selects the content pane; entering Terminal does not request the Overview image or volume catalogs. Leaving Terminal still unmounts its shell, while maximizing inside Terminal preserves it. Changing Box or organization resets Box-scoped UI state.

Overview presents provisioned CPU, memory and disk without implying measured usage. Configuration and activity share a compact panel; mounted volumes remain conditional. Long references wrap inside their fields. The status label reuses the list's presentation, including Pulling image. Existing lifecycle permissions and mutation behavior remain intact.

### Inspecting Box network policy

The Overview Network section distinguishes disabled, unrestricted, restricted,
and unknown outbound policies. Expand a restricted policy to inspect the exact
API-reported destination rules; rules may contain hostnames or CIDRs. The
console does not infer live traffic, reachability, or open guest ports.

Domains lists organization-owned bindings targeting this Box, including the
destination port. Other Boxes, application targets, and unbound domains are
excluded. Management permission is required to fetch and display bindings.
Loading, empty results, and failures remain distinct; refresh failures retain
known bindings with a retry action. Organization changes never reuse the previous
organization’s bindings as placeholder data. Only HTTP(S) URLs without embedded
credentials receive copy/open actions.

### Explicit tunnel request contracts

`ApiClient.prepareBoxTunnel(org, box, port, isPublic, signal)` sends an explicit
public access mode and validates the returned URI and descriptor. Private
creation is unavailable in the Console: private requests are refused locally before
any HTTP request. A capability read cannot guarantee which server handles a subsequent
write during rolling deployments. This frontend change uses existing API endpoints.

`revokeBoxTunnel` deletes the declaration for a port without checking Box state
or inbound access. Both methods reject ports outside 1–65535 before making a
request and apply bounded request timeouts. They do not automatically retry
mutations. Refusals are distinguished from uncertain outcomes: transport failures
or malformed creation responses may follow a successful server mutation. Error
objects never retain the response or token. URI values must be strings; URL-parser
coercion cannot turn a malformed response into a usable descriptor. Public descriptors
must have a null token.

The Overview Create tunnel action uses these methods directly.

### Creating and revoking tunnels

Create tunnel first checks whether the Box can serve a tunnel and whether inbound
access is enabled. Enabling inbound also restores previously configured tunnels
under their existing access policies. Unknown inbound state offers Refresh status;
the console never guesses that a failed enable request succeeded.

The port form explicitly discloses public access before submission: anyone with the
URL can access the port. It offers no Private option or access-token controls. The
configured result shows its exact port and public access mode. Closing the dialog does not
revoke access. The console clears its local result on Box, organization, client,
or permission changes and aborts outstanding requests, including inbound enablement.
Cancellation stops the client from waiting; it cannot undo a mutation already
accepted by the server. Reopen the Box to read its current inbound state.

Revoke by port remains available for stopped Boxes and disabled inbound access.
A result-specific revoke targets that exact port. Uncertain creation locks the
submitted port and offers revocation instead of retrying creation. Existing
connections can survive revocation; new requests are blocked after cache expiry.

### Shared control surfaces

Text fields, selectors and resource filters share a neutral inset surface. Floating
menus and tooltips use a shallower shadow than dialogs and sheets.

Shared controls use 8px corners and panels use 12px corners. Joined controls share an outline and keep visible keyboard focus.

Form bodies show subtle scroll edges only when more content is available. Resource
names use the technical-value font while preset labels remain interface text.

Grouped inputs and textareas inherit their InputGroup surface and focus ring; the inner controls remain transparent without an inset shadow. Standalone fields retain their subtle inset surface.

### Content tabs and template filters

SDK example languages use the shared underline tabs and semantic icons. Template
categories remain compact selected choices, with category icons and wrapping at
constrained widths.

Selecting a language changes only the displayed example. The SDK example's Quickstart link uses the shared link color.

Box pages, Image views and CI views look the same but are links, because each opens its own route.
They use `TabsNav` and `TabsNavLink`, so people can open one in a new browser tab or copy its address.
Use `Tabs` only when switching content inside one route.

Tab moves between these links, and the open one has `aria-current="page"`. Product analytics records a click on them
as control `a` with its destination, not as `tab`.

### Billing history refresh feedback

The Wallet tab retains loaded invoices and credit activity while refreshing. A failed refresh shows a retry notice above the cached table; first-load failure uses the shared resource error state instead of an empty table. Pagination remains available when the cached response includes its page count.

An unsuccessful refresh does not mean the wallet has no records. Both histories keep their existing query keys and payment operations; Retry repeats only the read request.

### Organization section hierarchy

Billing and Settings section headings share the resource heading layout: a quiet uppercase label, optional count, divider and optional action. Existing SectionTitle callers delegate to the shared heading so dense management panels use one hierarchy.

Interface labels use the sans-serif role. Currency, quota and plan-comparison values use monospace with tabular figures for scanning; this does not change amounts or billing behavior.

### Resource review scenarios

With mock mode enabled, add `?preview=resource-empty`, `?preview=resource-error`, or `?preview=resource-loading` to a resource page. These opt-in handlers produce empty collections, failed reads, or pending reads across the resource families. Remove the parameter and reload to return to normal fixtures. Empty CI responses retain zero-used capacity and valid account/CI limits, so the summary and Edit limit remain available.

`/dashboard/boxes?preview=fleet` adds seven Boxes and synthetic usage samples on initial load. Search for `work` to see four matches in the mock fleet.
The `web-api` fixture includes outbound allow rules for Network inspection.

A filtered Box list with no matches uses the same clear-filter state as other resources. Clear filter resets the search and selected statuses. An empty organization opens Quickstart.

### Recovery regression coverage

The dashboard suite exercises clipboard success and refusal, public tunnel descriptor
validation and actionable errors, lifecycle labels, and keyboard access to checkpoint
and runner failure reasons. CI tests also cover repository disclosure without changing
the selected account, missing runner metadata, and explicit retries that retain cached
connections and runners. These tests use the existing frontend API contracts.

## Organization context

After authentication, users with multiple organizations select an organization before
organization business providers mount. One organization enters directly; zero
organizations offers refresh and another-account recovery. Invitation and email
verification URLs complete their existing scoped flow before this gate applies.

The active organization appears below the BoxLite name. Multiple memberships
open a compact switcher showing names and complete IDs; search appears above five
memberships.

The profile menu contains account actions. Open **Developers → API Keys** for the selected organization’s credentials.

Selection is stored in tab-local sessionStorage with the authenticated user ID.
Reload and token renewal restore a valid confirmation; explicit logout clears it.
The legacy localStorage ID is a compatibility hint, not a login confirmation.
A missing or removed selection returns multiple-membership users to the chooser.
The server remains responsible for authorizing every organization API request.

Switching validates membership without changing the current permission context,
saves the session, then performs a full document navigation. This discards in-memory
query state and connections. Resource lists retain their section without query/hash;
Box, Image and App details return to their lists. In Applet, the destination shows
the selected organization's Apps or its access request page. Switching from Organization, Privacy or Billing opens
Boxes unless you are [redeeming a coupon](#coupon-links) in Wallet.
Non-list pages ask before discarding edits or terminal connections. Running Boxes
continue running. This conservative route warning is not general form-dirty tracking;
list-page modal editors already block access to the header.

A failed membership request or session write leaves the current context intact and
shows a retryable error. After a successful email action, the Console replaces
the completed link in browser history.

| Link | Console sequence | Recovery |
| --- | --- | --- |
| Verify email | Verify once → select organization → open Billing and announce **Email verified** | Open Billing manually if verification or selection fails |
| Join organization | Accept once → refresh memberships → select organization → open Members | Check the invited address if acceptance fails. If only selection fails, choose **Retry switch** |

GitHub CI authorization callbacks save the authenticated
user’s organization session before returning to GitHub connections, including attempts started
before the session selection rollout. Storage failure keeps a retry action on the callback.

### Referral links

Owners of ambassador organizations can open **Organization → Settings → General → Referrals**
to choose a sharing channel and copy the full URL.
The total counts organizations referred across all channels.
If the total fails to load, you can retry it and
still copy the link.

### Local organization review

From `apps/`, run:

```sh
VITE_MOCK_MULTIPLE_ORGANIZATIONS=true node scripts/start-dashboard.mjs --target=mock --host 127.0.0.1 --port 3187
```

The existing MSW worker supplies three synthetic memberships. Without the flag,
mock mode has one organization. Mock resource fixtures are shared: these previews
verify navigation and UI, not backend resource isolation. Review with real accounts
having distinct memberships and resources before production rollout.

## Signing out and switching accounts

During session restoration, the public frame shows the brand and the Boxes title on a direct inventory visit.
On narrow screens, the static **Name or ID** and **Filter** labels occupy the same space as the search controls.
Search terms, account details, organization names and interactive controls wait for access checks.

Hosted sign-in, registration checks, sign-out and account switching use the same delayed status.
After five seconds in an entry wait, **Contact support** becomes available.

Press **Back** from hosted sign-in or cancel at the provider to return to
[the BoxLite homepage](https://boxlite.ai/). The Console discards the pending
destination and sends no callback parameters or referrer to the homepage.

The Console marks the history entry that starts sign-in. A cached page checks
that mark on `pageshow` with `persisted` set. A new document checks it during
history traversal before starting authentication.

The Console recognizes cancellation after the provider library validates the
callback. It treats `access_denied` with no description or with
`User did not authorize the request` as cancellation. Other descriptions,
invalid state and token exchange failures leave an error visible.

When restoring a saved organization, the public frame stays visible until
membership is confirmed. If access cannot be confirmed, choose an organization.
Invitations, email verification, App permissions and details use delayed status
in the workspace.

GitHub authorization keeps **Back to GitHub connections** available while the request runs.
Account checks retain their request timeouts, and admitted Console sessions stay
mounted during background refreshes.

The profile menu separates **Switch account** from **Sign out**. Switching warns
that unsaved edits and Console terminal connections will close; running Boxes
continue running. It clears the local identity, organization selection and query
cache before requesting standard OIDC `prompt=login`. Onboarding and
no-organization recovery use this same account-switch entry. Authentication returns
through the existing registration and organization gates: one membership enters
directly; multiple memberships restore a validated per-user preference or require selection.

Sign out clears the Console session first, then requests RP-initiated logout with
the captured ID-token hint. If local storage cannot be cleared, the page offers
retry without claiming success. If provider logout fails after local clear, it
reports that BoxLite is signed out and offers account choice. Browser Back never
replays an account-switch URL. No global Google/GitHub logout is requested.

| Action | Sequence | Result |
| --- | --- | --- |
| Sign out on `https://app.boxlite.ai` | Console clears session → provider returns opaque state to Console root → OIDC client validates pending logout | Open `https://boxlite.ai/` without a query, fragment or referrer |
| Unmatched logout callback | Stay in the Console and report the failed confirmation | Retry sign-out |
| Switch account | Clear local session → provider receives `prompt=login` → validate account and membership | Resume the requested page |

The homepage replaces the logout callback in browser history. The Console keeps its
`no-referrer` policy throughout sign-out.

When sign-in fails, the Console waits for **Sign in** or **Use another account**.
For example, retrying `/dashboard/user/invitations?id=123#accept` keeps both the
invitation ID and `#accept`. A protected link takes precedence over any older
destination in that tab.

**Sign in** retries ordinary provider authentication. **Use another account**
requests `prompt=login`.

Only local Console return destinations are accepted. The GitHub recovery route
retains its path without callback credentials. OIDC callback parameters and logout
routes are excluded from return destinations.

Explicit account exits discard pending GitHub connection metadata, while ordinary
reauthentication preserves it. Silent renewal and ordinary reload preserve the current
organization. Authentication resets connections and in-memory state before another identity enters.

The hosted identity provider owns the login page. `prompt=login` requests
reauthentication. This opens the provider login instead of a Console-owned account
chooser. Verify changing the identifier and social/enterprise connections against
the deployed provider; forcing reauthentication does not prove every upstream
connection supports account switching.

For local review, the mock dashboard signs in with its default fixture and does not
render an account chooser or simulate an identity provider's login page. It cannot
validate entering arbitrary credentials or switching real provider accounts.

To test another identity, explicitly open `/dashboard?authDebug=1` and expand
**Developer fixtures**. The fixture buttons are development tools, not saved login
accounts; they reload the document using the selected test identity. Normal mock
sign-in returns to the default fixture. Resources remain shared fixtures and do not
test server-side data isolation. The panel is absent without the explicit flag;
normal previews show only the Preview marker. Authentication failure and cancellation
are covered by the auth flow tests rather than a simulated provider page.

Organization entry remembers the last explicitly selected organization per user in local storage as a preference, separately from the active tab session. After login, a remembered organization is restored only if it is in the current organization list and membership is confirmed. Failure falls back to selection. Logout clears the active session, while the preference remains; it never grants access. First-time multi-organization users still choose, and single-organization users enter directly.

In mock mode explicit account switching reports that real authentication is required and does not sign in a default identity. Use the dev target for hosted-login verification.

For local authentication transition review, the mock target accepts
`/?authPreview=loading` to hold the shared loader, and
`/logout?authPreview=slow` or `/logout?switch=1&authPreview=slow` to delay
mock navigation by 2.5 seconds. Account switching still reports that the real
sign-in service is required; these fixtures do not simulate an identity provider.

### Attached secrets

Choose **Open full page → Overview → Attached secrets** to inspect the secrets configured for a running or stopped Box.
Members with `read:secrets` can see each name, allowed hosts and header names.
Copy the guest variable name, such as `BOXLITE_SECRET_OPENAI`, to reference its placeholder in the Box.

Credentials and header templates stay hidden. The host list describes routing rules and cannot confirm network connectivity.

An empty list means the Box has no configured secrets. If the request fails, choose **Retry**.
Manage saved secrets under [Secrets](#organization-secrets).

### Box startup settings

Select a Box, choose **Open full page** and look under **Overview → Configuration**.
**Entrypoint** and **Command** show the overrides saved when the Box was created, even while it is stopped.
Each quoted string is one argument.

| Entrypoint | Command | Meaning |
| --- | --- | --- |
| `["node"]` | `["server.js", "--port", "3000"]` | Start Node with three arguments |
| `["/init"]` | No override | Run the saved entrypoint without the image's command |
| No override | No override | The Box supplies neither override |
| Not available | Not available | The server did not report either setting |

These settings describe startup configuration. They cannot confirm what is running or whether an application is ready.
Starting a process in Terminal leaves them unchanged.

Anyone who can read Box details in the organization can see the arguments.
Keep credentials in [Secrets](#organization-secrets).

Configuration also shows the main command's exit code (including zero), privilege mode,
allocated GPUs, labels and environment variable names when available.
Environment values stay hidden.

**Last activity** shows the most recent recorded use of the Box.
**Last event** shows when its record changed.

### Existing Box lifecycle policy

Overview includes a read-only Lifecycle group within Configuration. Values come
from the current Box response, with no creation defaults: zero intervals and
`false` are Disabled, while missing fields are Not available. Durations preserve
seconds using mixed day/hour/minute/second units. Auto-delete measures the delay after a
successful stop. With four hours of idle time and a one-hour deletion delay,
the dashboard sends 14,400 seconds for stop and 3,600 seconds for deletion.

Auto-resume reports the stored configuration. A failed refresh keeps the
last known values visible and offers **Retry**.

The default mock account's `web-api` has a 15-minute idle stop and a 75-minute
deletion delay. The fleet preview uses a one-hour deletion delay.
`batch-worker` disables all three options.

### Box detail workspace sizing

Overview and Terminal share the available workspace width and page gutters, so
the return link, title, actions and tabs stay anchored when switching views.
Overview uses a responsive two-column grid with adjacent field labels and values.
Only a running Box reserves a viewport-height terminal shell.

The existing terminal ResizeObserver refits rows and columns without replacing
the session when the viewport changes.

A stopped Box shows a compact bordered panel with guidance and Start Box, replacing
the header Start in this view. The action uses the existing permission check and
start mutation. The action stays disabled through the post-start detail refresh; starting waits for the Box state, and
a failed start retains a local notice alongside the existing API error notification.
Startup progress uses a polite status region; failures use a separate alert.
Read-only members receive permission guidance. Overview keeps its header Start.

For mock layout review, open `/dashboard/boxes/mock-box-stopped` and its
`/terminal` route. Compare desktop, ultrawide, narrow and zoom-equivalent CSS
viewports with the sidebar and drawer.

Mock fixtures verify layout and action wiring. Guest connectivity requires a running backend.

## Subscription cancellation

Owners can cancel from Billing Overview or the Plans current-plan card using one shared dialog with optional feedback. See [subscription cancellation](docs/subscription-cancellation.md) for the request contract, retry behavior, release dependency and local mock review instructions.

## Organization secrets

Open **Resources → Secrets** for the selected organization.

Members with `read:secrets` can inspect routing details. Members with `write:secrets`
can create secrets and delete those they can see. System administrators have both permissions.

### Create a secret

Choose **Create secret** and search by provider, service or host. When the organization
has no secrets, members with both permissions can choose a shortcut or **Browse all 19 providers**.

- **Provider preset** — Check the allowed host and request header shown in the form.
  Paste the API key, token or other requested credential into **Secret value**.
- **Custom secret** — Enter the value and at least one trusted host, one per line.
  You can edit the first header, which defaults to `Authorization` and `Bearer {value}`.
  **Add header** opens a blank row.

Use a distinct name for each header and
exactly one literal `{value}` per template, with no other braces.

Use 1–64 ASCII letters, digits, hyphens or underscores for the name. Names
like `registry-pull` and `registry_pull` conflict in the same organization.

Choose **Create secret** to save. The value stays hidden after saving.
The dashboard clears your draft when you choose **Back**, close the form,
save or switch organizations.

### HTTPS service presets

Each preset replaces an existing header on HTTPS requests to its allowed host.
Use the HTTP drivers listed below for databases. Native database connections
and AWS request signing fall outside these presets.

The six shortcuts cover OpenAI, Anthropic, Gemini, DeepSeek, OpenRouter and GitHub.
The full chooser also includes the services below.

| Service | Allowed host | Enter | Request header |
| --- | --- | --- | --- |
| [AWS Bedrock Runtime](https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys.html) | `bedrock-runtime.us-east-1.amazonaws.com` | Bedrock API key for US East (N. Virginia) | `Authorization: Bearer {value}` |
| [Discord](https://docs.discord.com/developers/reference) | `discord.com` | Bot token | `Authorization: Bot {value}` |
| [Google Cloud Storage](https://docs.cloud.google.com/storage/docs/getting-bucket-metadata) | `storage.googleapis.com` | OAuth access token | `Authorization: Bearer {value}` |
| [Google Sheets](https://developers.google.com/workspace/sheets/api/reference/rest/v4/spreadsheets/get) | `sheets.googleapis.com` | OAuth access token | `Authorization: Bearer {value}` |
| [Hugging Face Hub](https://huggingface.co/docs/hub/en/security-tokens) | `huggingface.co` | Access token | `Authorization: Bearer {value}` |
| [MongoDB Atlas Administration API](https://www.mongodb.com/docs/atlas/configure-api-access/) | `cloud.mongodb.com` | OAuth access token | `Authorization: Bearer {value}` |
| [MySQL via PlanetScale HTTP](https://github.com/planetscale/database-js) | `<region>.connect.psdb.cloud` or `<provider>.connect.psdb.cloud` | Username and password | `Authorization: Basic {value}` |
| [OpenTelemetry OTLP/HTTP](https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/extension/bearertokenauthextension/README.md) | Your trusted HTTPS collector | Bearer token | `Authorization: Bearer {value}` |
| [Postgres via Neon HTTP](https://github.com/neondatabase/serverless) | `api.<region>.<cloud>.neon.tech` | Postgres connection URI | `Neon-Connection-String: {value}` |
| [Qdrant Cloud](https://qdrant.tech/documentation/cloud/cluster-access/) | `<cluster-id>.<region>.<provider>.cloud.qdrant.io` | Database API key | `api-key: {value}` |
| [Slack Web API](https://docs.slack.dev/apis/web-api/) | `slack.com` | Access token | `Authorization: Bearer {value}` |
| [Twilio](https://www.twilio.com/docs/usage/requests-to-twilio) | `api.twilio.com` | API key SID and secret | `Authorization: Basic {value}` |
| [Weights & Biases](https://docs.coreweave.com/products/wandb/ref/python) | `api.forge.coreweave.com` | API key only | `Authorization: Basic {value}` |

For PlanetScale, Neon, Qdrant and OpenTelemetry, enter one exact hostname
without a scheme, port, path or wildcard. Choose a trusted collector that
accepts bearer tokens. The collector controls its response and could echo
the credential back to the Box.

For Basic authentication, enter the original credentials. The dashboard
encodes the ASCII `username:password` pair locally in Base64 before saving.
Twilio uses the key SID as the username and Weights & Biases uses `api`.

For Cloud Storage, Sheets and Atlas, enter an OAuth access token.
The form rejects JSON keys. BoxLite does not refresh expired tokens.

### Inspect or delete a secret

Press **/** to search the current page by name or any allowed host. The search
stays active across pages. A provider icon identifies a single matching host.

Select a row to see all hosts, request header templates, the guest placeholder
and the immutable ID.

**Copy variable name** copies only the environment variable
name, such as `BOXLITE_SECRET_OPENAI`.

To remove a secret, open the row menu, choose **Delete** and confirm the name.
A Box that references the secret prevents removal, even while stopped. Destroy the
referencing Box before retrying.

After an interrupted creation or deletion, the Dashboard refreshes the organization's
readable list. Check it before retrying an interrupted creation. Retrying an open
delete confirmation targets the originally selected ID.

In `start:mock`, Secrets are managed in the browser for the current session. The
mock stores routing metadata and discards the entered credential value.

### Use saved secrets in New Box

With `read:secrets` and `write:boxes`, choose **New Box** on a secret’s row.
The form shows that secret and its hosts above **Size**.

Choose **Remove** (× on phones) to undo the selection. With nothing selected, the request
omits `secrets`.

Choose **Add secret** in New Box to search loaded names and hosts.
Use **Load more secrets** for later pages. Check the secrets you need and choose **Done**.

Both the picker and your selection show every allowed host below the secret name.
As on the Secrets page, a single matching host identifies the provider.
A lock marks secrets with multiple hosts or an unrecognized host.

Readers with `write:secrets` can also choose **Create new secret**.
Saving selects the new secret and stores it in the organization even if you cancel
the Box or creation fails. Switching organizations clears the selection.

The API resolves names when creating the Box. A reused name can select a
different credential or different hosts. Any process in the Box can use the
credential on its allowed hosts.

The guest variable holds a placeholder. For example, with the `openai` preset,
set `OPENAI_API_KEY="$BOXLITE_SECRET_OPENAI"` for a client that requires an API key.

The client must send the configured `Authorization` header. The proxy replaces its
value only on HTTPS requests to `api.openai.com`. See the
[injection rules](../../docs/reference/configuration.md#secrets).

Provider icons come from @lobehub/icons-static-svg 1.107.0 under the
[MIT license](public/providers/LICENSE.txt) and Simple Icons 16.41.0 under
[CC0](src/assets/templates/SIMPLE-ICONS-LICENSE.txt). Slack and Twilio use
Simple Icons 11.15.0 under the same CC0 license.

## Agents preview

1. Set `AGENTS_CONSOLE_ENABLED=true` in the selected stage environment version.
2. Apply the pre-deploy database migration and deploy the API, Runner and dashboard.
3. Reload the console and create a new agent. Sessions created while the switch was off were not indexed.

`GET /api/config` exposes the switch as the optional boolean `agentsConsoleEnabled`.
The dashboard hides Agents when the value is missing or `false`.
With the switch off, the API disables the hosted routes and keeps existing agent calls available.

When the setting is present, mdeploy checks `agentsConsoleEnabled` at
`/api/config` after applying the API. A mismatch fails verification after the
rollout and does not roll it back. Previews and Runner-only deployments skip
this check.

Run the [cloud smoke test](../e2e/README.md#agents-console-rollout) to verify
the organization list as well.

In **Agents**, choose a program, account and model. Check who pays for model usage,
describe the task, optionally add a public GitHub repository as `owner/name`, then select **Start**.

The task and settings stay fixed during submission. If setup fails, select **Edit and try again** to revise the task.
When setup finishes, the Dashboard opens chat or the program's terminal in its own Box.

The **Agents** heading includes an **Agent accounts** link. Use it to set up a provider even when the task has no account picker.
Use the back arrow on **Agent accounts** to return to **Agents**.

In the **Account** menu, use Home and End to reach the first and last entries. Arrow keys move between entries.
Escape closes the menu and returns focus to the account button.

On a phone, the task settings wrap above **Start**. Each agent shows its repository when available, with any request for input and the update time underneath.

Inside a conversation, the view controls and Box link share a row. Long drafts, queued messages and attachments scroll within the reply area so you can keep reading the conversation.

In Chat, expand a command to read its full text and scroll through the output. Failed commands with details open automatically.
Commands without details wrap in place.

Expand a file change to read the full path.
To scroll a large results table, press Tab to focus it, then use the arrow keys.

Where a personal sign-in is available inside the Box, the task is optional. Choose **Open** and sign in
in the terminal. After a stop, the Box keeps your files but you need to sign in there again.

### Connect a ChatGPT plan with a code

When your organization has one member and [the operator allows it](../api/README.md#chatgpt-with-a-one-time-code), connect your plan once and use it for Codex in every Box. A plan connected this way does not work in OpenCode.

1. In **Agent accounts**, choose **Connect** next to **ChatGPT subscription** and copy the code.
2. Choose **Open ChatGPT**, enter the code and approve. The dialog then shows **Connected.**

- Never enter a code that someone sent you. It would connect your plan to their account.
- If ChatGPT refuses the code, allow device codes in ChatGPT under **Settings → Security**. In a ChatGPT workspace, its owner may have to allow them.
- A code works for 15 minutes. If it runs out, choose **Try again**.
- **Remove** stops every agent that uses the plan at its next request.

### Use ChatGPT across agent Boxes

In a single-member organization with ChatGPT enabled, open **Agent accounts** and connect **ChatGPT subscription** once.
Choose **ChatGPT** for each new Codex or OpenCode agent that should use your plan.
Removing the connection cuts off model access for all linked agents and keeps their Boxes and files.

When the CLI is enabled, choose **Codex** and **ChatGPT**, check **Open in terminal**, then choose **Open**.
The task is optional.

Closing the tab leaves the terminal running.
Stopping the Box clears the CLI conversation history and keeps your files and the link to your plan.

For an independent login, choose **ChatGPT in Codex CLI (separate sign-in)** and **Open**.
Choose **Sign in with Device Code** in the terminal and finish on the OpenAI page.
This login lasts until the Box stops.

Check [device code permissions](https://learn.chatgpt.com/docs/auth#login-on-headless-devices) if the option is unavailable.

### Connect a Claude subscription for chat

When the operator enables Claude subscriptions for chat, connect once without opening a terminal.

1. In **Agent accounts**, choose **Connect** beside **Claude subscription**. Give the plan a name.
2. A personal plan follows you across organizations. Only you can select it. Owners can choose
   **Share with the organization** to let members start agents with the plan.
3. Choose **Continue in browser**, then **Open Claude**. Approve in the new tab and paste the
   authorization code into the original dialog within five minutes. If the network drops,
   the dialog checks whether Claude is still waiting. It retries status checks until the
   original deadline. Only **Connect** submits a code. Closing the dialog cancels the pending sign-in.
   If you already have a Claude Code setup token, choose **Use a setup token** and paste it instead.
4. Choose **Connect**. In **Agents**, select **Claude Code**, the saved account and a model.
   Check who pays, enter the task and choose **Start**.

Anyone with access to the Box can spend on its plan, even a personal one.
The chat shows teammates whether the organization or the workspace owner pays.
If the Dashboard cannot confirm who pays, you can edit your draft and retry the check before sending.

In **Agent accounts**, drag a subscription or use its up and down arrows to change the order.
Personal and organization plans have separate lists. Only an owner can reorder organization plans.
For Claude Code, the picker prefers your available accounts over shared accounts and subscriptions
over API keys in the same list. You can choose a different account, including one waiting for reset.

Browser sign-in renews automatically. BoxLite checks usage every five minutes, even when the chat is idle.
In **Agent accounts**, you can choose **Refresh usage** for your plans. Only an owner can refresh an
organization plan. Checks less than two minutes apart reuse the latest reading.
Imported setup tokens require manual renewal and report usage only through Claude messages.

**Last reported** shows the percentage used in each reported 5-hour and 7-day window.
Reading and reset times use your local time. Readings at least ten minutes old show **Out of date**.
If a check fails, the last reading remains visible for up to an hour. Missing usage is unknown.

If Claude rejects a sign-in, choose **Renew** to reconnect under the same name and scope.
By default, renewal ends access for existing agents, including those with the plan as a fallback.
To let those Boxes and their members spend
on the replacement plan, select **Keep existing chats on this subscription** before signing in.
**Remove** always ends access. The Boxes and files stay.

An owner can turn on **Require personal Claude subscriptions for this organization**. Claude chats that use
an organization plan or fallback key lose access. Owners can still remove saved organization plans.

### Claude limits and fallback

Claude chat preselects up to four compatible fallback plans in your saved order. It skips plans waiting
for a reset. Review who pays under **Fallback plans** before starting. **Turn off fallback** clears
both the plan list and the fallback agent. Owners can disable automatic fallback for the organization.
When automatic fallback is disabled or every plan is at its limit, the picker keeps the first plan
in your preferred order.
**Try again** shows the next retry time. If Claude omits the reset time, BoxLite waits an hour.

Once all selected Claude plans reach their limits, Codex or OpenCode can continue in the same Box and chat.
If you are the only member and have connected ChatGPT for Codex, the picker preselects that plan.
Choose **Off** in the fallback agent picker to stay with Claude and keep your other Claude plans.
API keys always require an explicit choice.
Check the agent, payer and model before starting. Personal-only policy excludes organization keys too.

Chat shows the new agent, model and payer after a switch. The choice lasts for the rest of the chat.
While the new agent works, use **Queue** for follow-ups or **Stop** to interrupt.

If **Start** gets no answer, retry without editing. The Dashboard keeps the same account, model,
fallback list, fallback agent and request key even if a plan reaches its limit or resets. Before changing the request,
check **Agents** to see whether the original Box is running.

Chat shows the new payer when a plan changes. While an active turn waits for a reset, the Box stays
running. Choose **Stop** to cancel the wait. Sending a new message replaces the waiting turn.

**Claude in terminal** uses a separate sign-in inside each Box.

### Choose who pays

Open **Agent accounts** from **Agents** or the profile menu. You can also choose **Manage agent accounts** in the task's account picker.
Select **Add named key**. Choose a provider, name the key
and enter the provider's settings. Available programs and models depend on what the server enables for that account.

For Microsoft Foundry, enter the resource name and at least one OpenAI or Claude deployment name.
For an OpenAI-compatible server, choose **Chat Completions** or
**Responses**. For Ollama, leave the server blank for Ollama Cloud or enter an HTTPS address ending in
`/v1`.

- To limit access, enter a comma-separated list of provider model IDs without the OpenCode prefix.
- The organization owner can share API keys and set a default. A compatible personal default takes precedence.
  OpenCode Go keys stay personal, including in a team.
- Check the selected account before starting, since anyone with access to the Box can spend on its key.
- Use **Test** to check access and **Replace** to rotate a key with the same settings. Removing a key
  ends access for agents that rely on it, including as a fallback. The Box and files stay.

For named API keys, **Fallback** starts off. Select up to four other keys in the order to try
on quota exhaustion. The server checks the provider, model, endpoint and API format.
See [Claude limits and fallback](#claude-limits-and-fallback) for subscription defaults.

Changing the model clears your selection. Two Foundry keys can match for one deployment and use different APIs for another.

Agents started with ChatGPT or OpenCode Go do not offer fallback. Use **Turn off fallback** to clear the list before launch.

The person who started the agent can see which named key is active, any switch and any usage or reset
time the provider reports. If quota runs out, return to the same chat or terminal after reset.

After a quota failure, **Switch and continue** appears if a fallback is available and no work is running or queued.
Check the name and scope first. The switch changes who pays for the whole Box.

Switching keeps the conversation, files and draft. It never sends a message or replays a partial turn.
Review the work already done, check the current payer and send a new message when ready.

The Dashboard checks who pays after you switch. When a check fails, the timing determines whether you can send.

| When the check fails | What happens to your draft |
| --- | --- |
| Before the Dashboard confirms the new payer | You can keep editing. **Send** stays disabled until the next successful check. |
| After the Dashboard confirms the new payer | You can keep editing and use **Send**. |

If the choice changed or the switch went unconfirmed, the Dashboard checks the current payer again.
If the same fallback remains, **Confirm switch again** retries the switch.
**Back to message** returns to your draft without retrying.

A delayed switch can still finish, so check who pays before sending after reset.

If the provider rejects a key, replace it or ask the organization owner to replace it, then continue.

### Server endpoints

The page reads the hosted agent routes above and these. [Agent accounts](../api/README.md#agent-accounts) and
[Agent starts](../api/README.md#agent-starts) describe how the API answers them.

| Route under `/v1/{organizationId}` | Use |
| --- | --- |
| `GET /agent-accounts` | Personal and shared accounts, the end of a one-time code sign-in or its `sign_in_error`, available models by program, `fallback_ids_by_model` for each named key and permission to manage shared keys |
| `POST /agent-accounts/{provider}/connect` | Saves the `key` it is given, or answers with a sign-in address and, for a one-time code, the `code` |
| `POST /agent-accounts/chatgpt/complete` | Finishes the sign-in when ChatGPT sends the person back to **Agent accounts** |
| `POST /agent-accounts/claude-plan/connect` | Starts an NDJSON stream for the name and scope. Keep it open after receiving the attempt ID, Claude URL and expiry. Include the account ID to renew. |
| `POST /agent-accounts/claude-plan/attempt` | Send the same account details with `attempt_id` and `action` set to `check` or `cancel`. Only an attempt still waiting for a code can return `waiting: true` or be cancelled. |
| `POST /agent-accounts/claude-plan/complete` | Submit the same account details with the attempt ID and code, or a setup token. For renewal, send the same `keep_chats` choice on both requests. Returns the saved account ID. |
| `POST /agent-accounts/claude-plan/usage` | Send the ID of a subscription with `auto_renew: true` as `{ "id": "…" }`. Read the account list again after the 204 response. |
| `DELETE /agent-accounts/claude-plan/{id}` | Remove one Claude subscription |
| `POST /agent-accounts/claude-plan/policy` | An owner changes `personal_only` or `automatic_fallback` independently. The account list returns `claude_personal_only` and `claude_automatic_fallback`. |
| `POST /agent-accounts/claude-plan/order` | Submit `ids` with the complete ordered list of up to 100 subscription IDs in one scope. |
| `POST /agent-accounts/{provider}/test`, `DELETE /agent-accounts/{provider}` | **Test** and **Remove** |
| `POST /agent-keys`, `POST /agent-keys/{id}/test`, `DELETE /agent-keys/{id}` | Add, replace, test and remove a named key |
| `GET /agent-keys/boxes/{boxId}` | Current payer, recovery status and any next fallback for the person who started the agent. Claude chat teammates see payer scope and status. A handoff returns the active `fallback_agent` and `model`. |
| `POST /agent-keys/boxes/{boxId}/switch` | Switch to the fallback shown for this `revision`. A stale choice returns 409 |
| `POST /agent-starts/terminal` | Open a private terminal. Send `account` and `model` together to use the connected ChatGPT plan with Codex. Omit both for in-terminal sign-in |
| `POST /agent-starts`, `GET /agent-starts/{id}` | Start an agent, then follow its phase until `done` or `error`. A Claude plan can include `fallback_agent` with `agent`, `account`, full `model` and a named key’s `credential_id`. |

The API never returns saved credentials. The Dashboard sends each entered key, code or setup token once
and does not save it.

How the page reads `GET /agents`:

- **`account`:** only the person who started the agent gets it. The Dashboard looks up the named key by Box
  when this field is present. An empty answer means there is no named key.
- **`agent_id`:** `terminal` opens the native program. Claude chat uses `provider: claude` and a `claude_` ID.
  The Dashboard checks its payer even when the viewer does not receive `account`.
- **After a new sign-in:** existing agents can resume a renewed Claude connection only when its owner chose to keep chats.
- **`key_revoked`:** when it is `true`, the agent has lost its account for good, so the page offers a new agent.

### Radix versions

assistant-ui brings its own, newer Radix packages. `apps/package.json` therefore lists `react-focus-scope`,
`react-dismissable-layer` and `react-focus-guards` at the versions the Console's own dialogs and menus use.

Without them Yarn installs several copies, and a menu inside a dialog loses focus to the dialog.
Change them together with the other `@radix-ui` packages.

### Preview sample agents

`npm run start:mock` (from `apps/`) lists two sample agents, so you can review the page without a Box or an account.
`src/mocks/agent-fixtures.ts` holds the items that the API returns for them.

| Agent | What it covers |
| --- | --- |
| OpenCode in `agile-otter` | A running turn with a plan, an edit, a failed command and a pending approval |
| Codex in `web-api` | A finished turn with reasoning, a plan, file changes and a command |

- **Start** walks through every phase and opens a sample agent. No agent runs, so a turn stays active until you select **Stop**.
- The sample sign-in shows a made-up code and connects at once. It asks for nothing and stores nothing.
- Samples exist only in mock mode and reset on reload.

### Follow an agent

Agents are grouped as **Needs input**, **Working**, **Idle** and **Failed**. An agent whose Box is asleep is idle.
When a status read fails, the agent stays in its last known group until a read works again.

Use **Retry status** to check again. Until the status loads, you can keep
typing, but you cannot send a message or use **Send now**, **Edit** or
**Remove** on queued messages.

| While the agent | Control | Effect |
| --- | --- | --- |
| Works | **Queue** | Sends the message when the turn ends |
| Works | **Send now** | The agent reads the message at its next step |
| Works | The menu beside the button | Makes Enter queue (the default) or send now; Alt+Enter does the other one |
| Works | **Stop** | Ends the turn; the conversation and the queued messages stay |
| Has queued messages | **Edit**, **Remove**, **Send now** | Moves the text back above your draft, drops it, or hands it over |
| Waits for you | **Allow once**, **Deny**, or an answer | Carries on from there |
| Sleeps | A message, or **Wake** | Starts the Box |

- A reply appears while the agent writes it. The saved copy replaces it once the reply is complete.
- A message that cannot be sent returns to the message field.
- **Terminal** and **Preview** stay open while you switch views.
- Managed Codex chat has no queue and never asks for approval, so its commands run without one, with [every right of the Box user](../../docs/reference/agents.md#what-a-codex-agent-can-do-in-its-box).
- Managed Codex chat does not save a reply you stop. It stays on the page until the next turn or a reload.

Queued messages:

- **Send now** marks a message **At the next step**. After a reload it shows **Next** until the agent reads it.
- **Edit** and **Remove** only reach a message that still waits. One that started runs on, and the page says so.
- **Edit** puts the selected message above your draft. **Remove** leaves your draft untouched.
  If two messages have identical text, the other one keeps its place in the queue.
- **Edit** is offered up to 20 KB, because the agent can list a longer message shortened.
- After **Stop**, queued messages show **Waiting** and the agent is idle. **Send now** starts one; a new message runs after them.
- The browser keeps the Enter choice for every agent (`AgentFollowUps`).

### Change the model

The message field shows the agent's model and effort. `src/components/agents/ModelSettings.tsx` draws both pickers.

- A new choice goes with the next message and [stays for later ones](../../docs/reference/agents.md#models-and-effort).
- While the agent works or messages wait, both show what is in use and cannot change.
- A message that fails keeps your choice.
- The model shows only when there are two or more, and the effort only for a model that has levels.
- An agent whose models cannot be read shows neither. Older Boxes are one such case.

### Attach files

Pick, drop or paste up to 10 files of 20 MB each. `src/components/agents/files.ts` holds the limits.

- Each file goes to `/home/boxlite/uploads/<message>/<name>` in the Box, outside the repository.
- The message lists the paths, and the agent opens the files with its own tools. Whether it can read an image depends on the model.
- Names lose path separators and control characters. A repeated name gets a number, such as `shot-2.png`.
- A failed upload keeps the message and its files in the message field.
- Pasted spreadsheet cells and rich text stay text, although the clipboard also holds a picture of them.

### When a Box stops

The page listens to an agent only while it works, because an open event stream keeps the Box running.
An idle or waiting agent's Box can therefore stop by itself, and the agent then shows as **Idle**.

- History is saved in the Box, so a sleeping Box shows its conversation once it wakes.
- If an approval was waiting, OpenCode asks for it again after the wake.

### Read an agent

The page follows an agent with two [public reads](../../docs/reference/agents.md) and never sees a record in the agent's own format:

| Read                           | Tells                                                 | How often                                                 |
| ------------------------------ | ----------------------------------------------------- | --------------------------------------------------------- |
| `GET …/agents/{agentId}/state` | What the agent does now, what waits, and what it asks | Every 5 seconds, and after an event                       |
| `GET …/agents/{agentId}/items` | What was said and done, newest first                  | Every 2 seconds while the agent works, and after an event |

`state` does not say how the last turn ended. For an agent at rest, the list also reads the newest item and its turn.
A failed turn shows as **Failed**, although Codex then reports `unknown`.

**Joining pages.** A page holds up to 100 items, so one long turn can fill several. `src/api/agent-history.ts` keeps what it has read:

1. It reads back to the newest held item that can no longer change.
2. It replaces everything above that item with what it just read.
3. With nothing held, it reads back to a message from the person, up to 1,000 items.

**Show earlier messages** goes on from the oldest held item. If the agent refuses that place, the conversation is read afresh.

**What a read does to the Box:**

- It never wakes a sleeping Box and does not count as using a running one.
- It starts the agent's service if that is down. OpenCode then goes on with a turn that was cut off, so a tool call can run twice.
- An open list therefore resumes such a turn seconds after its Box starts. **Stop** ends a turn; stopping the Box only pauses it.

An approval or question comes from `state`, so the person can answer it even while the items cannot be read.

### Preview an app

**Preview** lists the ports that something in the Box listens on. It opens nothing by itself.

- **Make a public link** turns on inbound access for the Box and creates a public tunnel. Anyone with the link can open the app.
- Turning on inbound access also opens the Box's earlier public links again, so the page says so first.
  It reads the setting again on each click, and asks once more if someone turned inbound access off meanwhile.
- While inbound access is off, a remembered link is not shown, but **Stop sharing** still revokes it.
- If only the link fails, inbound access stays on, and the page then shows it as on.
- **Stop sharing** revokes the port's current tunnel, even one made elsewhere since; inbound access stays on.
- The API cannot list tunnels, so each browser remembers the links it made.
- **Turn it off** revokes the port's tunnel when it was made elsewhere, including a private one.
