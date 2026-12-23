# Reconcile server evidence

Run the offline tool from `apps/` with workspace dependencies installed.
Feed one JSON document over stdin. The tool prints aggregate JSON and makes
no network calls. A malformed snapshot or mixed environments cause a nonzero
exit without printing the input.

```sh
node --import tsx api/scripts/reconcile-server-events.ts <<'JSON'
{
  "environment":"test","from":100,"to":200,
  "server":[
    {"environment":"test","at":110,"org":"o","event":"box.create","activity_schema":"1","correlation":"a","outcome":"requested"},
    {"environment":"test","at":120,"org":"o","event":"box.create","activity_schema":"1","correlation":"a","outcome":"success"}
  ],
  "posthog":[],
  "trials":[{"environment":"test","at":130,"org":"o","id":"trial","kind":"trial_started","forced":false}],
  "payments":[]
}
JSON
```

This yields one server-only Box, one trial, zero settled invoices and unknown
card bindings. See the [tests](src/analytics/server-reconciliation.spec.ts)
for replay, conflict and attribution examples.

## Input contract

Use Unix milliseconds and the half-open interval `[from,to)`. Set
`environment` to `prod`, `stage`, `dev` or `test` on both the snapshot and
every row. Each row needs an opaque `org` and the business timestamp `at`.
When comparing server logs with analytics, filter by the business timestamp
on both sides. Allow for delayed log writes when selecting physical partitions.
Record any cutoffs limiting coverage and check for unparseable timestamps.
Validate source coverage before combining exports. Omit a source or use
`null` for denied, incomplete or unavailable reads. Use `[]` only for a
verified empty source or a payment export with explicit unresolved counts. Never include emails, card details, checkout URLs,
provider identifiers or raw webhook payloads. Use consistent temporary
pseudonyms for join keys across inputs and discard them after the run.

### Box creation

Populate `server` and `posthog` independently from the API business stream
and its analytics projection. Use the same time range, deployment and
`box.create` event. Map the API's non-cloud event to activity schema
`"1"` as in [AnalyticsService](src/analytics/services/analytics.service.ts).
Require this schema on the analytics side. Map `organization.id` to `org`,
`correlation.id` to `correlation`, and `event.outcome` to `outcome`
(`requested`, `success` or `exception`). Optional `actor`, `user` and
`auth` come from `actor.kind`, `user.id` and `auth.method`.

The earliest supplied success per organization and Box determines inclusion.
Include prior rows to resolve cross-midnight requests or older replays.
Without lookback, uniqueness and missing requests describe only this window.
`matched` compares actual keys. A delivery difference alone cannot distinguish
consent, timing or ingestion failures. A single user must own every request
for that key, all at or before success. `apiKey` further requires every
request to use `api_key`. These counts measure Boxes, including internal
traffic, and cannot establish unique people or first activation.

### Billing

Use canonical business receipts, each with a stable `id`. Supply the original
effective time even on redelivery. The ID must survive webhook retries.

| Source | Required evidence |
| --- | --- |
| `cards` | `kind: "card_bound"` from a committed binding. Exclude holds and setup redirects. |
| `trials` | `kind: "trial_started"` for an effective paid-plan trial, with boolean `forced`. Forced trials are excluded. |
| `payments` | `kind: "payment"` with payment ID, `purpose`, `status`, integer `amountMinor`, boolean `providerCharged` and `path`. Supply `invoice` for settled charges. `subscription` is optional. |

Only successful (`succeeded`), positive, provider-confirmed subscription
charges linked to a settled invoice in the same organization qualify.
Exclude wallet credit, verification, top-ups, refunds and disputes. Use
`direct` or `trial_conversion` only with explicit billing evidence, `other`
for renewals or upgrades and `unknown` for unresolved paths.
The [schema](src/analytics/server-reconciliation.ts) lists accepted enums.

Identical receipts count once. Conflicting versions and competing successes
on one invoice are quarantined. Every successful charge claims its invoice
including charges with conflicting versions. Review `conflicts` and `missingInvoice`
before interpreting confirmed counts. These diagnostics and receipt replay
counts cover all supplied history before `to`. Set `allPaymentHistory`
only with verified complete history through the cutoff. Otherwise
`firstPaidOrganizations` stays null.

If the payment export can separate verified receipts from unresolved
charges, send the confirmed rows in `payments` and add `unresolvedCharges`
with separate nonnegative counts `inWindow` and `undated`. An undated charge
can predate the reporting window. Do not allocate it to the current day.
Use `paymentReview.status` to interpret the result.

- `unavailable` means the payment source was omitted or null.
- `partial` means there are unresolved charges, payment conflicts or missing
  invoices. Counts include verified receipts only. An empty export with
  unresolved charges yields null payments. First-paid counts stay null.
- `complete` means the supplied window has no known settlement gaps.
  Claims about first payment still require full history.

Optional `intents` contain `tracking_version: 2`, `operation` (`add_card` or
`change_plan`) and `attempt` from the Console's UUIDv4 `attempt_id`.
Supply the optional receipt `attempt` only when a trusted upstream link
preserves it. Exact matches require the same organization, operation and
attempt with the intent at or before the receipt. `organizationOnly` means
the organization appears in the supplied intent set for that operation.
It establishes neither causation nor a paying user. Never apply the
Console version filter to server evidence.
