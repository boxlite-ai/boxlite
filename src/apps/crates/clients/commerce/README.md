# Commerce client

Construct one `cp_commerce::Commerce` per environment. Pass the public API base
(`BILLING_API_URL`), the internal base (`USAGE_EXPORT_URL` or the public URL's origin),
a credential provider for `USAGE_EXPORT_TOKEN`, and `cp_http::Config` to `Commerce::new`.
Both bases accept path prefixes. The client loads the bearer on every HTTP request,
disables redirects and caps each public request at two seconds. Use HTTPS outside
loopback. Call `close().await` on shutdown. The client never caches authorization decisions.

| Method | Request | Existing protocol |
| --- | --- | --- |
| `plans` | GET /plan | [Ordered catalog](../../../../../apps/api/src/boxlite-rest/commerce-box-limit.service.ts) |
| `organization_plan` | GET /organization/{id}/plan | [Current plan and resource grant](../../../../../apps/api/src/organization/services/organization-box-limits.service.ts) |
| `billing_states` | GET /internal/billing-states | [Balance batch](../../../../../apps/api/src/box/services/box-billing-state.service.ts) |
| `publish_usage` | POST /internal/usage-events | [Closed periods](../../../../../apps/api/src/usage/usage-event.ts) |
| `publish_snapshot` | POST /internal/allocation-snapshot | [Open allocations](../../../../../apps/api/src/usage/open-allocation.ts) |
| `referral_organization` | GET /internal/organization?referral-code=… | [Referral lookup](../../../../../apps/api/src/commerce/commerce-internal.client.ts) |

## Metering

Pass closed periods with UTC epoch milliseconds, vCPU, GPU and GiB quantities.
The client derives the [v1 event key](../../../../../apps/api/src/usage/usage-event.spec.ts) before
rounding memory for billing. Each snapshot replaces the entire open allocation set.
An empty snapshot clears it. Persist periods in the caller's outbox and reconcile
unknown write outcomes before replay. The client sends each batch once. Mapping
lifecycle records to complete billing periods and scheduling exports remain caller
responsibilities.

The [admission layer](../../../api/COMMERCE.md) manages plan caching, entitlement selection and quota versions.
Other services can use this crate directly without depending on the API or Valkey.

## Local checks

Run `make cp-test CRATE=cp-commerce` from the repository root to exercise the
Commerce HTTP protocol against a loopback recorder.
