# Versioned Console analytics steps

The Console endpoint accepts `tracking_version: 2` for onboarding steps, plan selection and
confirmation clicks, and `console_billing_step`. The [step contract](../shared/console-steps.ts)
defines each action's required fields and rejects unknown properties. Unversioned pageviews
and clicks keep their existing format. The tracking version is independent of the consent notice version.

For example, `welcome_viewed` over Billing keeps `/dashboard/billing` as its page
and sets `surface` to `welcome_dialog`. The pageview can carry the Billing tab. The dialog step omits it.
The API takes the identity from the authenticated session and checks organization membership.
A 204 acknowledges the request. Delivery still depends on the user and organization creator grants.

The scoped preference response includes an opaque `usageRevision` when usage is
enabled. It binds delayed steps and checkout returns to the same member, organization,
creator and saved decisions. A new decision can invalidate an earlier attempt even
when usage remains enabled. Clients should drop delayed v2 steps when the revision is missing.
Deploy this API before the Dashboard. Pageview handling is independent of the revision.
