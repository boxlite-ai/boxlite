# Commerce client

Construct one `cp_api::commerce::Commerce` per environment. Pass the public API base
(`BILLING_API_URL`), the internal base (`USAGE_EXPORT_URL` or the public URL's origin),
a credential provider for `USAGE_EXPORT_TOKEN`, and `cp_http::Config` to `Commerce::new`.
Both bases accept path prefixes. The client loads the bearer on every HTTP request,
disables redirects and caps each public request at two seconds. Use HTTPS outside
loopback. Call `close().await` on shutdown. The caller owns the shared Valkey client.

| Method | Request | Existing protocol |
| --- | --- | --- |
| `plans` | GET /plan | [Ordered catalog](../../api/src/boxlite-rest/commerce-box-limit.service.ts) |
| `organization_plan` | GET /organization/{id}/plan | [Current plan and resource grant](../../api/src/organization/services/organization-box-limits.service.ts) |
| `billing_states` | GET /internal/billing-states | [Balance batch](../../api/src/box/services/box-billing-state.service.ts) |
| `publish_usage` | POST /internal/usage-events | [Closed periods](../../api/src/usage/usage-event.ts) |
| `publish_snapshot` | POST /internal/allocation-snapshot | [Open allocations](../../api/src/usage/open-allocation.ts) |
| `referral_organization` | GET /internal/organization?referral-code=… | [Referral lookup](../../api/src/commerce/commerce-internal.client.ts) |

## Admission

Use `with_shared_cache(valkey, env)` for multiple Pods. Call
`entitlements(org, quota_version, admin_limits)` with the current control-plane
version and administrator limits from the organization record. A nondefault triple
overrides the entire resource grant for this call. Defaults are 4 vCPU, 8 GiB of
memory and 10 GiB of disk. An empty subscription object or a suspended plan uses the
first catalog entry for the Box count. Only explicit `concurrencyLimit: null`
grants unlimited Boxes. Zero denies new Boxes. An unknown active plan triggers
one catalog refresh. An unverified response stops admission.

Concurrent requests in one process share a catalog loader and one loader per
organization. Valkey stores completed results. Both layers keep the same absolute
deadline, at most 30 seconds and bounded by catalog expiry. A single-key script
rejects older versions before writing the entitlement hash. Cache refresh leaves
reserved, used and queued counts untouched.

The current Commerce API supplies neither the control-plane quota version nor a
slice allocation. The caller coordinates version changes across slices, verifies
membership and rechecks expiry and slice version at reservation, including after
a queue wait. Balance polling and publication of an admission snapshot belong to
the elected collector. Treat an ERROR balance as unverified.

## Metering

Pass closed periods with UTC epoch milliseconds, vCPU, GPU and GiB quantities.
The client derives the [v1 event key](../../api/src/usage/usage-event.spec.ts) before
rounding memory for billing. Each snapshot replaces the entire open allocation set.
An empty snapshot clears it. Persist periods in the caller's outbox and reconcile
unknown write outcomes before replay. The client sends each batch once. Mapping
lifecycle records to complete billing periods and scheduling exports remain caller
responsibilities.

## Local checks

Run `make cp-test CRATE=cp-api CP_TEST_ARGS='--test commerce'` for HTTP protocol
checks. Use the [local environment](../local/README.md) and
`make cp-integration CP_GROUP=api` for the Envoy cache test, including a late
version 10 response racing a version 11 publication. Both use loopback HTTP.
