# New-user onboarding

An owner whose organization has no Boxes, running or stopped, enters Quickstart on every
sign-in. Everyone else enters Boxes. `/dashboard/welcome` redirects to Quickstart for
older links.

The Boxes page also forwards to Quickstart when a fresh count confirms the organization has no Boxes.
The navigation marks Boxes as current there.

BoxLite names the default organization after the part of the signup email before `@`.
For example, `ada.l+dev@example.com` gets **Ada.l+dev's Project**.
Accounts without an email start with **Personal Project**.

Existing organizations keep their names.
Owners can rename their organization in **Organization → General** and invite members.
Renaming an organization leaves the default membership unchanged.

## Welcome dialog

Console opens one dialog for owners on entry, on any page; members never see it. It has
no close button. Clicking outside the card or pressing Escape closes it.

**First visit in a browser.** The dialog welcomes the owner and offers the seven current
use cases as optional single-choice tiles.

- **Use case:** a choice is saved through `PUT /organizations/:id/onboarding`, on the
  primary button or when the dialog closes. The save keeps any note already stored.
- **Terms:** a notice links the Terms of Service and Privacy Policy. It records no
  consent; registration owns that record.

Manage [analytics preferences](README.md#product-analytics-preferences) from **Profile → Privacy**.

Closing records completion under `boxlite:welcome:<user>:<organization>` in local
storage, so the welcome does not return in that browser. With a use case picked, completion
waits for the save; if it fails, the welcome returns on the next load.

**No card on file.** With billing configured and no card in the wallet, every page load
asks for one in two steps. Step 1 notes Stripe's temporary $0.50 verification hold.

- **Eligible trial:** the dialog names every paid plan with a trial, for example "Try
  Starter or Team free for 3 days". Trial lengths come from the eligibility API.
- **Plan choice:** step 2 lists each plan by name, cheapest first. One line states the
  chosen plan's terms, such as "Free for 3 days, then $5.00/mo. Renews monthly until you
  cancel in Billing."
- **No trial:** the dialog makes no trial claim, and **Add payment method** runs the
  shared `useConnectCard` setup.

**Start free trial** sends the same upgrade request as plan confirmation. When billing
returns a checkout URL, Console goes straight to Stripe without showing the trial
offer again. If you stop checkout, reload Console to try again.

Stripe's card-setup page shows no price, so the terms line is the disclosure before
the card is taken. Billing finishes the subscription when Stripe returns there.

With a card already on file, the plan applies at once. Closing hides the prompt until the
next page load; every refresh asks again until the wallet reports a card.

Completion and closing only hide the dialog; they never change the entry page. The dialog
sends no analytics events, because the shared onboarding contract accepts its choice events
only from the retired Welcome page.

Plans, card setup and promo codes stay in Billing. The plan confirmation states the trial
and first charge whenever the owner is eligible, and always returns to Billing. A
card-setup return resumes the confirmed upgrade from Billing.

## Quickstart and prompt drafts

Quickstart offers SDK/CLI examples, console templates, and a prompt for a local coding agent.
Console creation uses the selected image, resource defaults, and startup command.
The PostgreSQL + pgvector template generates `POSTGRES_PASSWORD` in the Box environment.

1. Prompt text autosaves after one second and on blur, scoped to the organization and user; refresh restores it.
2. **Prepare prompt** saves a handoff snapshot; **Copy prompt** then writes locally without waiting for a network request.
3. Editing the request requires preparation again and invalidates the old copy confirmation and its retries.
4. Failed copy acknowledgements can be retried independently; each retry stays bound to the handoff actually copied.

Credentials are added only in the browser and never persisted in the handoff.
Switching user or organization clears displayed credentials and isolates late key-creation responses.
A successful copy does not establish deployment.

## Quickstart use case experiment

The experiment is off by default. Deploy the shared event allowlist to the API first.
Confirm [Use cases](https://docs.boxlite.ai/use-cases) contains the intended Cloud examples
and freeze the destination during the run. Build the dashboard with
`VITE_QUICKSTART_USE_CASES=true` to start and rebuild without it to stop.

The first hex digit of UUIDv5 (URL namespace, `quickstart-use-cases:v1:<OIDC subject>`)
assigns 0–7 to control and 8–f to link. The same account keeps its group across browsers
and organizations. Only the link group sees **Explore use cases ↗** below the selected
deployment method. It opens a new tab and leaves the current method and inputs intact.

With usage analytics enabled, read these `console_onboarding_step` actions on Quickstart.

| Action | Meaning |
| --- | --- |
| `quickstart_use_cases_entered` | Route entry at the pageview time with `selection` set to `control` or `link`. |
| `quickstart_use_cases_visible` | At least 1% of the link intersected the viewport in a visible tab. |
| `quickstart_use_cases_clicked` | The user activated the anchor. |

### Measuring first Box creation

Assignment covers signed-in visitors. Apply eligibility during analysis because Console
only knows the current organization's inventory. An empty organization cannot establish
that an account has never created a Box.

1. Keep each account's earliest entry, including those that never saw or clicked the link.
   Use registration and server history to select new external accounts with no prior success.
   Report consent coverage and unknown histories separately.
2. Match `box.create` requests to successes by organization and correlation ID. Attribute
   the result to the requesting account, including SDK requests and warm pool claims.
   Exclude automated requests and other members' activity.
3. Once 24 hours have elapsed, divide accounts with a request and success in that window
   by all eligible accounts in each group. Count each account once. Compare request rates
   separately from success rates. Use visibility and clicks only to diagnose the link group.

## Deployment

Deploy the additive migration and onboarding API before the dashboard.
See the [API persistence contract](../api/onboarding.md) for authorization,
validation, revision conflicts, and retention.

Regenerate both cloud API clients whenever the onboarding DTOs or controller change,
using the repository's pinned OpenAPI generator.

## SDK Quickstart previews

The Python, Node, Go, Rust, C, CLI and REST examples all follow three steps.
They create a Box with inbound networking enabled, run a command and start a
Python HTTP server on port 3000. Each example prints the public preview URL.

The URL is public and does not require the API key. The script leaves the Box
running with idle shutdown disabled, so it may continue to incur charges.

Choose **Stop** in **Boxes** to pause compute. With **Wake on access** enabled, a
preview request can restart the Box. Save any needed files and delete the
demo Box when finished to end access.

Save the three displayed parts in order in the named file, or use **Copy full
example**, then run the file once. Each section and the full example come from
the same template. The server source is included in the program, so users do
not need a second file or additional guest packages. See the
[installation command contract](README.md#sdk-and-cli-quickstart-readability).
CLI and REST discover the organization route through `/v1/me`;
these examples require curl and jq. Piped API keys bypass terminal echo controls;
an empty CLI tunnel response fails instead of printing an unusable preview URL.
Python, Node, Go, Rust and C pass a socket address to their tunnel SDK.
The CLI and REST API take a port.

Templates live in `src/lib/quickstart/templates`. Explicit step markers delimit
creation, execution and preview. Keep the Box and server running after the
local program exits. Dev acceptance tests should check the public page after
process exit, then remove only their own test resources independently.

Template validation rejects unknown template references and missing step sections
before returning copyable code. Boundary tests exercise both failures using the
real registry and template assets, preventing incomplete programs from reaching users.
