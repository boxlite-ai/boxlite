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
Owners can rename their organization in **Organization → Settings → General** and invite members.
Renaming an organization leaves the default membership unchanged.

## Welcome dialog

Console shows Welcome to owners on entry on any page. Choose **Skip**, click
outside the card or press Escape to stay on the current page. Members skip Welcome.

**First visit in a browser.** The dialog welcomes the owner and offers the seven current
use cases as optional single-choice tiles.

- **Use case:** a choice is saved through `PUT /organizations/:id/onboarding`, on the
  primary button or when the dialog closes. The save keeps any note already stored.
- **Terms:** a notice links the Terms of Service and Privacy Policy. It records no
  consent; registration owns that record.

Manage [analytics preferences](README.md#product-analytics-preferences) from **Profile → Privacy**.

Closing records completion under `boxlite:welcome:<user>:<organization>` in local
storage, so the welcome does not return in that browser.
Closing with a use case selected starts a save. If that request fails after dismissal, the welcome returns on the next load.
If the owner changes the use case after an earlier save, dismissal saves the changed answer once; an unchanged answer is not saved twice.

If a save fails while the dialog is open, retry or choose **skip**.
Escape also skips after a visible failure without repeating the save.

Dismissing the dialog during a save cancels the checkout step. A successful save still marks Welcome complete.

**Using credit.** Welcome offers a card when the current wallet confirms
no card on file and a nonpositive available balance.
A positive balance lets an owner complete the first visit with **Get started**.
Loading, failed or missing balances do not trigger the offer.

Verified owners with billing enabled can choose **Redeem code** in Welcome, check the destination
organization, enter a coupon and choose **Redeem**. As in Wallet, manual
redemption leaves the plan unchanged. Coupon links follow their
own claim and card verification flow.

| Owner action | Result |
| --- | --- |
| Choose **Back** before submitting | Welcome keeps your selected use case without redeeming the code. |
| Submit a code | Welcome pauses checkout. Both Welcome and Wallet prevent another manual redemption for this organization until the request and refresh finish. |
| Edit a rejected code | The error clears. Choose **Redeem** to submit the correction. |
| Redeem successfully | Welcome closes and the wallet refreshes. |
| Submit, then dismiss or switch organizations | The request may finish for the original organization. A late reply cannot open checkout or show a success message in the new context. |

For example, an owner submits a code for A and switches to B before the response arrives.

```text
Submit for A → Switch to B → Redemption succeeds for A
                              ├─ A’s cached wallet needs a refresh
                              └─ B keeps its balance and shows no confirmation
```

**Adding a card.** The offer returns on each page load while the wallet
meets those conditions. Step 1 notes Stripe's temporary $0.50 verification hold.

- **Eligible trial:** the dialog names every paid plan with a trial, for example "Try
  Starter or Team free for 3 days". Trial lengths come from the eligibility API.
- **Plan choice:** step 2 lists each plan by name, cheapest first. Arrow keys change
  the selected option. The chosen plan, trial length and monthly renewal price
  stay beside **Start free trial**.
- **No trial:** the dialog makes no trial claim, and **Add payment method** runs the
  shared `useConnectCard` setup.

**Start free trial** sends the same upgrade request as plan confirmation. When billing
returns a checkout URL, Console goes straight to Stripe without showing the trial
offer again. If you stop checkout, reload Console to try again.

Stripe's card-setup page shows no price, so the terms line is the disclosure before
the card is taken. Billing finishes the subscription when Stripe returns there.

If a card appears while the dialog is open, review the plan in Billing.
A payment challenge can require further action. See [payment recovery](README.md#plan-changes-and-payment-recovery)
before making another purchase.

Dismissing the dialog keeps the current page open. The next visit checks
the wallet again.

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
