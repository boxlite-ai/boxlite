# Billing Plans comparison

## Design

Overview shows the current account's plan, wallet and quota. A View plans action
opens the independent, URL-addressable Plans tab. Plans uses a grouped comparison
table, adapted from the Modal Plans page reviewed on 2026-11-17. Plan names,
prices and actions form the column headers; one shared feature label per row
replaces repeated card lists. Desktop uses natural page scrolling with the plan header pinned below the app
header. Narrow layouts use a bounded table viewport with pinned feature labels.
Monthly prices use `/mo` and wrap below the plan name when space is tight.
Owners see a tinted column and a top border on their current plan. The
subscription documentation link follows the table.

The authoritative benefits are from Notion `11·16 新的订阅计划`
(41a8d8d971798052930bfdcdb28e3877), with the product definitions: Free is
presented as Pay as you go and creation concurrency means total Boxes held.

The Plans page preserves the order of self-serve catalog entries and appends Custom.
When the catalog includes Starter (legacy), all members see it after Custom.
Its header shows the name and price without a purchase button.

Owners still
see the current plan or scheduled start date when applicable.

The retired name matches regardless of case or whitespace. A $5 Starter
still uses the regular Starter price check. Unrecognized names such as Go
keep their catalog labels and receive no Starter benefits in the table.

Owners can manage existing subscriptions
and move to a current plan. The retired plan cannot be purchased, selected for
a new downgrade, recommended in Create Box or used to start a trial.
A downgrade scheduled before retirement still appears with its original start date.

For Starter, Team and Starter (legacy), Usage funding shows the catalog
allowance followed by “included quota, then wallet”. Included usage value
uses the same amount. The preview uses $100 for Starter, $1,000 for Team
and $20 for Starter (legacy).

The Starter trial offer shows the duration returned by Commerce
(default three days) and requires card verification. The comparison lists 80
Boxes, concurrency of 80 and a Box size of 2 vCPU, 4 GiB memory and 20 GiB disk.
These display values do not set the resource limits enforced at creation.

Starter (legacy) displays its fee and included usage from the catalog.
Its comparison column shows 40 Boxes and concurrency of four.

The price check uses the catalog's actual monthly fee. A mismatched price
sends the owner to support.

Overview retains the current account's actual
quota and timestamps. A pending conversion keeps the trial window until
Commerce returns the paid cycle.

Hosted secrets and key management are the same capability per product clarification,
shown once as Hosted secrets. Undefined
Funder support and Region support are omitted pending product clarification.

## Interaction contract

Billing tabs use `?tab=overview|plans|usage|wallet`, preserving other parameters.
Browser back/forward and direct links restore the selected tab. Owners can use
existing current/scheduled/upgrade/downgrade actions. Other members can compare
public plans but are directed to their organization owner to change a plan.
For owners with confirmed subscription data, accounts without a live subscription show the zero-priced PAYG tier as current,
matching Overview, and cannot enter subscription checkout for that tier.
The upgrade action uses the catalogue plan ID and the existing confirmation route.
Loading uses a status message; unspecified values include screen-reader text.

Retention is split into its reference point and maximum time after that point:
PAYG uses overdue time; paid tiers use subscription end. All apply only when
payment is overdue. These are maximum periods, not guarantees. Log retention
has no documented duration and is kept separate.

### Free trial offers

Owners see a gold ribbon beside the action on plans with a free trial, for example **Free Trial 3 Days**.
It fits inside the existing button row and wraps in narrow columns. For this offer, the **Trial eligibility**
row reads **3 days · card verification required**. Owners can retry from Plans if offers are temporarily unavailable.

| Plan actions | With a three-day trial |
| --- | --- |
| ![Starter and Team plan actions](trial-header-before.png) | ![Trial ribbons beside the same actions](trial-header.png) |

## Validation

Check Overview-to-Plans navigation, direct URLs and history, catalogue loading,
error/retry and empty states, owner/non-owner actions, and cancelled/scheduled
plans. Verify unchanged confirmation targets, exact catalogue prices, missing
facts versus unsupported, and retention reference points. Inspect desktop light
and dark themes, sticky headers, keyboard focus and narrow horizontal scrolling.

### Scroll overflow regression

The comparison scroll container establishes a positioning containing block. This
keeps absolute screen-reader labels inside its clipping boundary, so the page
ends after the documentation link even when the table scrolls internally.
Keep the hidden caption and unspecified-value text; removing them loses semantics.

Check both themes with the mock catalogue at CSS viewports 1450×643,
1160×514 and 966×429 (100%, 125% and 150% equivalents for that initial viewport).

With default preferences, expect a sidebar at 1450px and 1160px. At 966px, **Show sidebar** opens a drawer.

At 1160×514, scroll outside the table to the page end and verify that the documentation link stays visible.
Focus the table and use arrow keys to reach the last row and rightmost column.
The feature column and plan header stay pinned and Custom remains reachable.

Browser regression: compare document scrollHeight against the documentation
link's bottom in document coordinates plus 48px of allowed page padding, or the
viewport height if larger. Before the fix this failed (1829px versus a content
bottom of 589px); afterward the same assertion passed (613px). This measures
rendered overflow rather than checking for a CSS declaration. Browser zoom menus
and non-Chromium engines were not exercised; the viewport equivalents were.

Screenshots use synthetic mock data at the same 1160×514 CSS viewport:
[before: blank outer scroll](../../../../docs/contributing/investigations/assets/billing-plan-scroll/before.png),
[after: bounded outer scroll](../../../../docs/contributing/investigations/assets/billing-plan-scroll/after.png),
and [light theme: final row and Custom column](../../../../docs/contributing/investigations/assets/billing-plan-scroll/end-light.png).

## Local preview

`http://127.0.0.1:3198/dashboard/billing?preview=subscription-cards&tab=plans`
uses the existing mock catalogue matching the supplied screenshot. No real
checkout or payment is performed by this preview.

Use `/dashboard/billing?preview=trial-eligible&tab=plans` in the mock dashboard to see the Starter
and Team ribbons for an owner with a default card and no subscription.

## Source audit (2026-11-17)

- Names: PAYG is the display name replacing for Notion Free; Starter and
  Team use the document names. Prices are 5 and 100, with no inferred period.
- Bonuses: 20 and 400, no inferred issue frequency, expiry or credit type.
- Trial availability and duration are shown per plan.
- Box limits: 20/40/1000 total Boxes, 1C·2G·10G / 2C·4G·20G / 16C·32G·100G,
  and 2/4/1000 maximum runtime concurrency. CI sharing is a table row, not a footer.
- Retention: overdue-only, with the reference point and maximum offset separated.
- Included facts: public URLs, CI projects, domains, bandwidth, volumes, images,
  warm-up, virtualization, observability and 20 organization members.
- Higher tiers include lower-tier capabilities, per the product clarification on
  2026-11-17. Team includes the usage dashboard. Hosted secrets are 2 / 5 /
  Unlimited, including unlimited Team secrets. Key
  management is included in this same row, not a separate capability. Resource limits increase across all
  three tiers; public URLs and log retention are present throughout; paid CI
  capabilities carry from Starter to Team. Commercial terms, overdue retention
  reference points and coming-soon statuses remain explicit rather than inherited.
  Custom remains negotiated; the inheritance rule applies to the three standard tiers.
- Coming-soon API key limits and SSO remain explicitly coming soon.
- Funder support and Region support are absent from the public comparison until
  their meanings are confirmed. The document's “Double Limited of Free” does
  not override its explicit Team values.
- Starter uses the approved five-dollar display, matching the public website
  and subscription documentation. The included bonus remains 20.

Earlier presentation decisions retained: no Free or zero-monthly headline for
PAYG, aligned plan actions, no shared-slots jargon,
Max Box size wording, members away from the top, and independent Plans navigation.
Per-card expand/collapse is intentionally replaced by the approved comparison
table. The comparison tab preserves the existing active/scheduled indicators.

Contact actions open https://boxlite.ai/contact in a new tab; the Console does
not display a support email. Custom uses the Book a call label.

## Screenshots and evidence

All screenshots use mock accounts. The baseline uses the main-branch mock
catalogue; the final screenshots use the subscription-cards preview catalogue.

| Before | Plans |
| --- | --- |
| ![Before](before.png) | ![Plans dark](plans-dark.png) |

[Light theme](plans-light.png) · [Mobile](plans-mobile.png)

Dashboard tests: 147 files / 1,585 tests passed. Production build passed.
The catalogue-reordering regression failed before the mapping fix and passed
afterward. Workspace lint reports three pre-existing module-boundary errors in
infra/deployment/release-audit-workflow.test.ts, outside this change.
Actual payments and backend enforcement were not exercised.
