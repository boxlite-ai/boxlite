# Commerce admission

Create one `cp_api::commerce::Commerce` per environment. Its constructor takes
the same endpoints, credential provider and HTTP configuration as the
[shared Commerce client](../crates/clients/commerce/README.md).
Close the client at shutdown. The caller owns the shared Valkey client.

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

## Local checks

Run `make cp-test CRATE=cp-api CP_TEST_ARGS='--test commerce'` for entitlement
policy and cache checks. Use the [local environment](../local/README.md) and
`make cp-integration CP_GROUP=api` for the Envoy cache test, including a late
version 10 response racing a version 11 publication. Both use loopback HTTP.
