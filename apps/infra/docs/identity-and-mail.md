## TL;DR

Keep cloud-specific sender setup separate from the shared OIDC, Auth0 login-policy and branding procedures.

# Shared identity and branding

[Infrastructure index](../README.md)

## OIDC application setup

Run infra commands from `apps/infra`. The API validates issuer/JWKS and audience; the dashboard
needs the SPA client ID and callback/logout/web-origin URLs for its actual public host.
`DASHBOARD_DOMAIN` overrides the dashboard host without moving `api.<STACK_DOMAIN>`.

For a new OIDC setup, follow the selected cloud’s [GCP](gcp/identity-and-mail.md) or [AWS](aws/identity-and-mail.md) procedure.
Other compatible OIDC providers need equivalent manual setup.
Application invitation mail and the identity provider's verification/reset mail are separate systems.

The branding target catalog includes dev, stage, and prod. Stage resolves to
`https://stage.boxlite.ai`, API `https://api.stage.boxlite.ai`, public issuer
`https://auth.stage.boxlite.ai/`, and customer tenant `boxlite-stage.us.auth0.com`.
Use `npm run auth0:universal-login -- preview --stage stage` after the stage API
and branding assets are reachable and the CLI is authenticated to that tenant.
Declaring a target does not create tenant resources or apply branding.
Adding a target changes the catalog-wide source digest; create a fresh preview
before applying, including when targeting an unchanged dev/prod entry.

Invitation emails use the deep cyan BoxLite wordmark from the dashboard at
`<DASHBOARD_URL>/auth0/boxlite-black-c4762aa9.png`.
The 206×64 px image displays at 103×32 CSS pixels, matching the height in the Auth0 reset email.

Keep the filename aligned with [Auth0 branding](../auth0/branding/README.md).
The invitation tests check the URL and confirm that the file exists in the dashboard’s public assets.

Sent invitations retain their image URLs. Before a [dashboard rollback](../auth0/branding/README.md#dashboard-rollback),
preserve those files and check the logo URLs in Auth0 and the account link Form.

## Auth0 Bot Detection

Dashboard first checks the local account through `/api/users/me`. An unknown
identity completes Turnstile verification through `/api/auth/register` before
the API creates its user and default organization. Database-email verification
remains in the login Action; API token verification does not require profile claims.
Already registered MCP users keep the existing audience and permission checks.


The [stage policy](../auth0/bot-detection.json) sets dev and prod to `when_risky`. Auth0 can challenge
risky email/password signup and login requests. Social connections are outside
[Bot Detection coverage](https://auth0.com/docs/secure/attack-protection/bot-detection#limitations).

Run from `apps/infra` with an Auth0 CLI session for the target tenant. Preview
requires `read:attack_protection`, and apply also requires `update:attack_protection`.

```bash
npm run auth0:bot-detection -- preview --stage dev
npm run auth0:bot-detection -- apply --stage dev
```

Use `--stage prod` for the production Auth0 tenant.

Preview shows the tenant, current policy, desired policy and monitoring mode. Apply
requires monitoring mode off for an active challenge policy. It updates only the
password challenge field and reads it back. Each stage needs its own policy entry.

Check new signup, returning password login, and password-backed account linking in dev.
Linking uses a noninteractive password grant, which can fail if Auth0 requires a
challenge. A successful normal login leaves risk-triggered linking unverified.

To roll back, restore the previous policy printed by the apply command to the stage entry and apply
again. A restore to `never` can run in monitoring mode. If a write result is uncertain,
preview the tenant again before retrying.

## Auth0 email-first login policy

Run this only for a dedicated BoxLite Auth0 tenant. Identifier First is a
tenant-wide setting. The selected database connection gets this behavior:

```text
new account       email -> 6-digit email OTP -> create password -> token
returning account email -> password -> token
password reset    email -> email OTP -> create password
```

Existing unverified database users receive a hosted Auth0 verification Form on
their next browser login. Social and enterprise connections, other Auth0
applications, and non-`auth0` subjects are outside this policy.

This policy uses Auth0's email OTP verification for signup and password reset;
it does not add email OTP as a passwordless login method. Password remains the
returning-user authentication method. If the connection already has a separate
email OTP login method, the reconciler leaves that operator-owned setting
unchanged.

For an existing database connection, first open Auth0 Dashboard > Authentication
> Database > the selected connection > Attributes, select **Activate**, confirm
the development-environment impact acknowledgement, and save the default email
attribute. Auth0 requires this one-time New Attributes Configuration activation
before the Management API can configure email verification OTP. Preview fails
before any writes when the activation is absent.

Authenticate with the Management API scopes used by preview, apply and rollback:

```bash
npm run auth0:login-policy-login
```

The policy requires an enabled email provider other than Auth0's built-in sender. Configure tenant mail
through the [GCP identity/mail guide](gcp/identity-and-mail.md) or
[AWS identity/mail guide](aws/identity-and-mail.md) before applying the login policy.
The application's SMTP configuration does not configure Auth0's sender.

For a tenant whose provider is already configured, reconcile the
templates alone. `--templates-only` takes no `--region`, writes nothing to
`emails/provider`, and never asks for a credential; it refuses unless the
tenant already has the same enabled non-Auth0 provider the login policy
requires, and unless `--from` is that provider's own sender — a template's
`from` overrides the provider default, so a mismatch would send the codes as an
address the provider cannot:

```bash
# The sender to pass is the provider's own; read it back first.
auth0 api get 'emails/provider?fields=name,enabled,default_from_address&include_fields=true' \
  --tenant <tenant.auth0.com>

npm run auth0:configure-email -- \
  --tenant <tenant.auth0.com> \
  --from <provider-default-from-address> \
  --templates-only \
  --apply
```

Preview the login policy, inspect the tenant/client/connection/resource plan, then apply:

```bash
npm run auth0:configure-login -- \
  --tenant <tenant.auth0.com> \
  --client-id <boxlite-spa-client-id> \
  --connection <database-connection-name> \
  --api-audience <OIDC_AUDIENCE>

npm run auth0:configure-login -- \
  --tenant <tenant.auth0.com> \
  --client-id <boxlite-spa-client-id> \
  --connection <database-connection-name> \
  --api-audience <OIDC_AUDIENCE> \
  --apply
```

For a non-production canary tenant only, skip `auth0:configure-email` and add
`--allow-test-email-provider` to both `auth0:configure-login` commands. This
uses Auth0's built-in sender and default templates; they do not appear as
Management API provider/template resources. The built-in sender is intended for testing, not production; verify current tenant limits before a canary.

Login-policy apply refuses before its first write when the Auth0 CLI's session
for the tenant lacks a scope it writes with, naming the missing ones: apply
spans the connection, prompts, a Form, two Flows and an Action, and a session
short one scope stops partway with resources already created.

Login-policy apply writes a mode-`0600` rollback journal under
`.sst/auth0-backups/` without client secrets. If apply stops partway, use the
exact rollback command printed in the error. The reconciler preserves unrelated
connection options and post-login Actions; it unbinds the superseded
`boxlite-custom-claims` Action. Retain successful journals: their created-resource
receipts are the proof required to reuse the otherwise opaque Auth0 Vault connection.
If a same-named Form or Flow differs from the checked-in graph, apply fails before
writing instead of backing up arbitrary remote payloads.

The post-login Action is upgraded in place instead. Every Action the
configurator writes ends with a stamp, a SHA-256 of the code above it. An apply
rewrites an existing `boxlite-login-policy` Action when that stamp still
matches, the code names this client, and the tenant runs exactly that code with
no draft pending. The journal keeps the deployed version's code, runtime and
trigger, so `--rollback` redeploys what ran before.

Any other Action under that name, such as one edited in the dashboard or
written before the stamp existed, stops the apply until it is removed or
`--replace-action` is passed; that flag journals its deployed version the same way.
An Action carrying secrets this tool does not set stops the apply either way,
before anything is written.

Before deploying the BoxLite API JWT guard, run all five live canaries against
the Auth0 tenant:

1. New database signup: email OTP, then password creation.
2. Returning database login with password.
3. Password reset with email OTP.
4. Existing unverified database login: Form, invalid-code error, resend, then success.
5. Social login remains unchanged.

The deployment order is intentional: Auth0 apply -> live canaries -> BoxLite
API deploy. The Action is the only email-verification gate: it denies an
unverified database user on every grant, refresh and device code included, so
no token reaches the API for one. Beyond the dashboard client and the MCP resource,
it covers any client asking for the API audience (`--api-audience`) and every
database connection. The API stores `email_verified` when a token carries it but
never refuses a token over it, since Auth0 leaves it out of tokens for third-party
MCP clients. On every stage, apply the Action and wait one access-token lifetime
before deploying an API without its own check: tokens issued earlier to an
unverified database user, for the MCP resource or for the API through another
client, must expire first, because the old Action did not gate them.
Both `auth0:configure-login` and `auth0:configure-mcp` load the stage `.env` and
refuse an `--api-audience` other than its `OIDC_AUDIENCE`; `auth0:configure-login`
also refuses one that names no Auth0 API on the tenant.

## MCP client sign-in

MCP clients such as Claude Code, ChatGPT, VS Code and Zed sign in to `/mcp`
by browser with an OAuth token whose audience is the stage's `MCP_RESOURCE_URL`.
Each client registers by its Client ID Metadata Document (CIMD); only the
reviewed documents in [`auth0/mcp-clients.json`](../bootstrap/auth0/mcp-clients.json)
are registered, and dynamic client registration stays off. Clients with no fixed
document (Cursor, Windsurf, Gemini CLI, MCP Inspector) use an API key instead.

Loomy uses its [published metadata document](https://loomy.im/oauth/client-metadata/boxlite.json).
New BoxLite users sign in to the dashboard once before connecting Loomy.

mdeploy sets `MCP_RESOURCE_URL` to `https://<api host>/mcp`, for example
`https://api.dev.boxlite.ai/mcp`; a stage value overrides it. Each stage then runs,
in this order:

1. Deploy.
2. `auth0:configure-login` with `--mcp-resource-url <MCP_RESOURCE_URL>` (see the end
   of this section), so the login Action gates logins for that resource.
3. `auth0:configure-mcp` (below), which creates the MCP API; pass the same
   `--connection` list to both its commands, since apply configures only those. Until it does, Auth0
   issues no token for the resource, so no MCP login can skip step 2's checks;
   browser sign-in is down in between, and API keys keep working.

Earlier builds served MCP at `/api/mcp`, and dev used `https://dev.boxlite.ai/api/mcp`.
Remove such a stage value before deploying: the API refuses any resource URL whose
path is not `/mcp` at boot. Its Auth0 API can stay; the API refuses its tokens.

```bash
npm run auth0:configure-mcp -- --tenant <tenant.auth0.com> \
  --resource-url <MCP_RESOURCE_URL> --api-audience <OIDC_AUDIENCE> \
  --connection <connection-a> --connection <connection-b>

npm run auth0:configure-mcp -- --tenant <tenant.auth0.com> \
  --resource-url <MCP_RESOURCE_URL> --api-audience <OIDC_AUDIENCE> \
  --connection <connection-a> --connection <connection-b> --apply
```

| Step | Auth0 default | Set by apply |
| --- | --- | --- |
| Tenant | `audience` parameter profile, CIMD off, no `iss` in authorization responses | `resource_parameter_profile: "compatibility"`, `client_id_metadata_document_supported: true`, `authorization_response_iss_parameter_supported: true` |
| MCP API | absent | identifier `MCP_RESOURCE_URL`; the `mcp-clients.json` scopes; user access needs a client grant, machine access denied |
| Each listed client | unregistered | registered from its CIMD document (validated by `clients/cimd/preview` first) as a `tpc_` client, found again by its `external_client_id`, plus a user grant to that `tpc_` id for the scopes |
| A CIMD client no longer listed | its user grant stays | the grant on the MCP API is deleted; grants of other clients and other APIs are left alone |
| Each `--connection` | application-level | `is_domain_connection: true`, so third-party MCP clients can sign in with it |

`authorization_response_iss_parameter_supported` adds the RFC 9207 `iss`
parameter to every authorization response. ChatGPT signs in as its stable
`https://chatgpt.com/oauth/client.json`, the document listed here, only from a
server that advertises it; otherwise it uses a per-callback
`https://chatgpt.com/oauth/{callback_id}/client.json` that no allowlist can name
([OpenAI: Authentication – Plugins](https://developers.openai.com/plugins/build/auth)).
Clients that do not check `iss` ignore it; the dashboard and the `boxlite` CLI
do not read it.

The preview calls `clients/cimd/preview`, which validates a document without
creating anything, and otherwise only reads. For a client-only rollout, apply
only when every planned write belongs to that client. Check tenant capacity if
the plan includes a new registration.

Preview and apply refuse a tenant
whose deployed, post-login-bound `boxlite-login-policy` Action is not the repo template, stamped and
hydrated by `auth0:configure-login`, for this exact `--resource-url` and
`--api-audience`, because that Action is the only email-verification gate: the API
never refuses a token over `email_verified`. An Action edited by hand fails, even when re-stamped.
Apply also refuses a tenant with active Rules, since CIMD logins fail while Rules run. It writes a mode-`0600` journal
under `.sst/auth0-backups/` before each write, and marks each write as sent before
sending it. Undo a run with `npm run auth0:configure-mcp -- --rollback <journal-path>`:
rollback deletes what a run created, looking up a create whose response never
arrived, and re-creates a grant a run deleted unless it is still there. It attempts
every entry, counts a resource that is already gone as undone, and then lists the ones
it could not undo; rerun it once the cause is fixed,
since undoing an entry twice is a no-op. A rerun of apply on a configured tenant
writes nothing.

So that MCP logins get the same email verification and account link as the
dashboard, pass the same URL to the login policy:
`npm run auth0:configure-login -- ... --mcp-resource-url <MCP_RESOURCE_URL> --apply`.
The Action then treats any login asking for that resource as a BoxLite login.
A later apply without `--mcp-resource-url` refuses an Action that gates MCP logins,
rather than silently dropping the gate; pass `--disable-mcp-login` to stop gating
them on purpose.
The scopes the API accepts from a token are checked against `mcp-clients.json` by
an API spec; see [MCP endpoint](../../../docs/contributing/architecture/platform/api.md#mcp-endpoint) for how they are enforced.

## Account linking at login

Google, GitHub and a password sign-up holding one address have to reach the
same BoxLite account. The link happens inside Auth0: the Post-Login
Action folds a login into the account that already holds its address once the
person proves that account is theirs, and nobody is asked to set a password.
BoxLite never receives a password.

Moving BoxLite's own rows is the one step Auth0 cannot take. Before it links,
the Action asks the API with `POST /api/auth/link/adopt`, a server-to-server
call carrying an HS256 bearer token signed with `OIDC_ACCOUNT_LINK_SECRET`. The
token names the user being folded as `sub` and the account that stays as
`primary_user_id`, with the audience `boxlite-account-link-adopt`, and is
refused once it is older than a minute. `GET /api/auth/link/status`, signed the
same way for the audience `boxlite-account-link-status`, answers
`{"known": true}` when BoxLite already has the user named in `sub`. Without the
secret both endpoints answer 404; a key shorter than 32 characters stops the
API at boot. The key reaches the API on both deploy paths: SST declares
`OIDC_ACCOUNT_LINK_SECRET` as a secret that defaults to empty, and mdeploy
fetches it from the stage's optional API group.

### The Action's part

The Post-Login Action looks at every interactive BoxLite browser login, through
the database connection or a social one, whose user has a single sign-in; a
user already linked reaches its account directly. A login without an address
keeps its own identity. A token refresh keeps the identity it has until the
next browser login, which spares the Management API a lookup per refresh. The
Action looks up the other users holding the address with a verified email; an
unverified one is left alone, since a stranger may have signed the address up.
If the lookup fails before a link page shows, the login goes through unlinked
and the next one looks again: Auth0 allows a free or trial tenant's Management
API 2 requests a second
([Rate Limit Policy](https://auth0.com/docs/troubleshoot/customer-support/operational-policies/rate-limit-policy)).
The flow:

1. An address the provider has not verified goes through the email Form's code
   first, as an unverified password account's does.
2. With no other account holding the address, the login goes on: it is the
   account. So it does when a password account with MFA, one whose
   `multifactor` list is not empty, holds the address: neither proof below
   checks a second factor, so that account is never linked.
3. When one of them holds a password, Google on a Gmail address goes straight
   on, since Google serves that mailbox and whoever holds it could reset the
   password anyway. Any other login meets the link page, which shows the
   address in a greyed-out field and asks for that password; the Action checks
   it with the password-realm grant through the link client, forwarding the
   browser's address in `auth0-forwarded-for`.
4. When only social accounts hold it, the mailbox is the proof. Google on a
   Gmail address, and a password sign-up's first login, whose address Universal
   Login verified moments ago, have proven it already. Otherwise the link page
   asks to continue to a code, and the email Form mails one there.
5. Once proven, the Action asks the API to move the data of every user it
   folds, then links them through the Management API, and makes the account
   that stays the token's subject.

A password proves its own account, and social accounts apart from it join at
their own next login; a Gmail sign-in proves the mailbox, so it folds them all
at once. The account that stays is one that already joins several sign-ins;
otherwise the highest-ranked, password before Google before GitHub, where this
login counts only when BoxLite already knows its user. A login BoxLite has
never seen therefore joins an existing account and makes no organization of
its own. The design, POL-735, lists every case.

A wrong password shows the page again with the reason, as often as the person
tries; Auth0's brute-force protection still counts each attempt.

Cancel, or loading the same render of the page a second time (a refresh, or
its address opened in another tab), links nothing. A user BoxLite already knows
goes on unlinked, and its next login asks again. A new one would get a second
account, so its login ends at the login page instead, and so does a login that
would show the page from a sign-in older than 15 seconds in its Auth0 session,
which is how the app opened again beside an open page arrives;
`event.authentication.methods` dates the sign-in. (The Action's `api.cache`
cannot mark the session instead: it is not shared between executions reliably.)
The Action ends these logins through `/v2/logout` on the login's own domain,
returning to the origin of an https redirect URI, the dashboard's, which the
client allows as a logout URL; a denial would keep the Auth0 session, and the
app's next login would come straight back to the page. The CLI's loopback
callback is not an allowed logout URL, so its logout carries no `returnTo`, and
Auth0 returns to the client's first Allowed Logout URL. The dashboard then
finds no session and sends the person back to the login page, where someone who
forgot the password uses its own reset. `mfa_required`, a blocked account, or
an API or tenant error ends the login with a message, and the next login starts
over; moving the data again is harmless.

The Action depends on three things outside its code:

- **The link Form** in `bootstrap/auth0/account-link-form.json` includes a Password field and two custom fields from `bootstrap/auth0/account-link-form/`.
  The Action enforces the password requirement so the Form allows Continue.
  - `account` displays the read-only address and hides the password field in code mode.
    `bootstrap/account-link-form.ts` resolves the fallback font and [36 px flat lockup](../auth0/branding/README.md#runtime-contract) on the stage dashboard origin.
    Unknown tenants keep Auth0's defaults.
  - `cancel` appears under Continue and answers `cancel` on click, reload or a previously stored render id.
    It calls `context.form.goForward()` to collect that answer. A Jump button would skip collection.
  - The Action supplies `title`, `lead`, `error`, `mode` (`password` or `code`), `address` and a fresh `render` id.
    Forms calls `update()` with resolved `{{vars.address}}`, `{{vars.mode}}` and `{{vars.render}}` parameters because custom fields receive no prefilled values.
    They require the custom domain configured by `publicOidcIssuer` in `auth0/targets.json`.
- **The link client**: a confidential client allowed the password-realm grant,
  with Trust Token Endpoint IP Header on so Auth0 honours
  `auth0-forwarded-for`, and granted `read:users` (the lookup) and
  `update:users` (linking) on the Management API.
- **Three secrets**: `ACCOUNT_LINK_SECRET`, the same key as the API's
  `OIDC_ACCOUNT_LINK_SECRET`, and the link client's `ACCOUNT_LINK_CLIENT_ID`
  and `ACCOUNT_LINK_CLIENT_SECRET`.

An apply given `--account-link-api-origin https://<api host>`, a bare https
origin the Action can reach from Auth0's cloud, creates the link client as
`boxlite-account-link` with the database connection enabled and those two
scopes granted. It journals the client and its grant, so `--rollback` deletes
them, reuses them on later runs, and refuses a same-named client with other
settings. It hydrates the origin and the tenant domain into the Action's code.

The same apply keys the Action with the three secrets: the client's id and
secret, read from the tenant, and the key from `AUTH0_ACCOUNT_LINK_SECRET`,
which the configurator reads from its environment, never argv, and refuses
under 32 characters or with surrounding whitespace, which the API would trim.
Auth0 never returns a secret's value, so every such apply rewrites all three;
that is how a rotated key arrives. The journal keeps the Action's code and no
secret, so `--rollback` restores the code and leaves the secrets in place.

Give the API the same key and
[deploy the stage](deployment.md#deploy-through-github-actions) before that
apply turns the link on. Until the API runs with the key, both endpoints answer
404 and the Action denies every login it would link.

```bash
export AUTH0_ACCOUNT_LINK_SECRET="$(openssl rand -base64 48)"
printf %s "$AUTH0_ACCOUNT_LINK_SECRET" |
  npm run mstage env set -- OIDC_ACCOUNT_LINK_SECRET --stage <stage>
# Deploy the stage, then turn the link on:
npm run auth0:configure-login -- --tenant <tenant.auth0.com> \
  --client-id <boxlite-spa-client-id> --connection <database-connection-name> \
  --account-link-api-origin https://api.<stage domain> --apply
```

The same apply creates the link Form as `BoxLite account link`, journals it
so `--rollback` deletes it, and refuses a same-named Form edited outside this
tool. With the origin, the Form's id and the secrets in the Action, the link
is on. An apply without `--account-link-api-origin` refuses an Action that
runs the link rather than leaving every later login unlinked; pass
`--disable-account-link` to rewrite its code with the link off. Its secrets,
the link client and the Form stay in place, and a later apply with the origin
turns the link back on.

A same-named Form whose contents differ, edited outside this tool or defined
anew, is rewritten only under `--replace-link-form`, which journals the old
contents for `--rollback`; that is how a changed definition reaches a tenant.
Verify the Form's PNG on the stage dashboard before replacing the Form.
Changing the Universal Login widget alone leaves the embedded Form URL intact.

### What the link moves

When a folded user already had a BoxLite user — it signed in before — the API
moves that user's organization memberships, role assignments, and API keys to
the user of the account that stays, in one transaction. Moving is idempotent: a
second move finds nothing left to move. A moved key whose name the staying user
already uses in that organization gets the folded user's provider as a suffix,
such as `ci (google-oauth2)`, numbered when that name is taken too. Boxes,
volumes, and usage belong to organizations and stay where they are. The staying
user keeps its own default organization; the moved one becomes its default only
when it had none. Organizations are never merged.

The API caches a validated key with its owner for
`API_KEY_VALIDATION_CACHE_TTL_SECONDS` (10800 seconds / three hours by default). Once the move commits,
it drops each moved key from that cache, so the key's next request reads its
new owner instead of waiting the cache out; a request already reading the
database during the move can still cache the old owner until it expires. If
Redis cannot be reached, the move still stands and the entries expire on their
own.

## Outbound mail

Use the [GCP SMTP procedure](gcp/identity-and-mail.md#application-mail) or
[AWS SES procedure](aws/identity-and-mail.md#application-mail) for the application sender.
When mail is disabled, invitations may be created without delivery. Verify application invitations
and identity-provider verification/reset messages independently.
An invitation email links to `<DASHBOARD_URL>/dashboard/user/invitations?id=<invitation>`, so set
`DASHBOARD_URL` to the console's origin, not to a path under it.

## Independent branding updates

The [Auth0 branding workflow](../../../.github/workflows/auth0-branding.yml)
runs when branding inputs change on `main`. Select **Run workflow** on
`main` to request the same checks and approvals manually.

After a successful main release the workflow checks for pending changes.
Package publication, cloud E2E and API deployment proceed independently.
If a new font or logo is missing, the branding check fails before requesting
environment approval.

Publish the assets and dispatch again or wait for the next release.
The retry compares the watched paths with the last main run whose production
job succeeded. A failed deployment stays pending, and a manual run always checks both stages.

```text
main change, retry or dispatch → check assets and production fixture
  → approve dev → apply and verify a returning user
  → approve production → apply and verify both public pages
```

Use the same commit for the workflow, theme, templates and
[English prompts](../auth0/branding/prompts/en). A new job checks that the
watched files still match main after approval. Only one branding run writes at a time.

Keep operators and provisioning jobs out of the same resources during a run.

Production wraps Auth0's widget in a [Liquid page](../auth0/branding/page.html)
with a separate BoxLite header and a side panel on wide screens. The production
theme hides the widget logo. Dev keeps the native layout and themed Scout logo.

A passing dev session proves the redirect and login flow. The production
fixture exercises the template before approval, and the production browser
checks its interaction with Auth0's actual markup after the update.
See [screen coverage](../auth0/branding/README.md#screen-coverage) for separate surfaces.

### Set up each environment once

Create protected GitHub Environments `auth0-dev` and `auth0-prod`.
Require approval and restrict each to `main`. Keep the stage names `dev`
and `prod` in the application configuration. Deploy the Console with direct
sign-in and the matching assets to both stages before the first run.

1. In production, [enroll the page template](#enroll-the-production-page-template) first.
   Provision the default `boxlite-console` theme and tenant logo using
   [Universal Login branding](#universal-login-branding). Confirm the two
   named Forms exist and their CSS is empty or has an intact BoxLite digest.
2. Create a dedicated machine-to-machine application in that tenant. Grant
   only the Management API scopes `read:branding`, `update:branding`, `read:forms`,
   `update:forms`, `read:prompts` and `update:prompts`.
3. Store the following values on the matching GitHub Environment. Keep
   credentials out of repository and organization secrets.

| Setting | Kind | Value |
| --- | --- | --- |
| `BOXLITE_MSTAGE_BOXLITE_APP_CONFIG` | Variable | Matching stage declaration, including registry and scan settings, without `roleArn` |
| `AWS_ACCOUNT_ID` | AWS variable | Account containing the stage artifact bucket |
| `GCP_WORKLOAD_IDENTITY_PROVIDER` | GCP variable | Provider restricted to the BoxLite repository |
| `AUTH0_ARCHIVE_SERVICE_ACCOUNT` | GCP variable | Email of the stage's dedicated snapshot writer |
| `AUTH0_BRANDING_CLIENT_ID` | Variable | Dedicated application ID |
| `AUTH0_BRANDING_CLIENT_SECRET` | Secret | Dedicated application secret |
| `AUTH0_VERIFICATION_FORM_ID` | Variable | ID of `BoxLite email verification` |
| `AUTH0_LINK_FORM_ID` | Variable | ID of `BoxLite account link` |
| `AUTH0_BRANDING_TEST_EMAIL` | Dev secret | Verified returning database user in an isolated test organization |
| `AUTH0_BRANDING_TEST_PASSWORD` | Dev secret | Password for that dev identity only |

Complete the test user's onboarding before the first run. Give the account
no administrative role or sensitive data. Unexpected MFA, bot checks or
account linking stop the test for investigation.

### Restrict archive access

Bind each snapshot writer to its own [GitHub environment subject](https://docs.github.com/en/actions/reference/security/oidc)
and the `auth0-branding/<stage>/` object prefix. Keep deployment identities
and their credentials out of these environments.

- On AWS, trust `repo:boxlite-ai/boxlite:environment:auth0-<stage>` with
  audience `sts.amazonaws.com` in `boxlite-<stage>-auth0-archive`.
  Allow only `s3:PutObject` under that prefix in the stage artifact bucket.
  [Require conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes-enforce.html).
  The writer rejects role chaining.
- On GCP, grant `roles/iam.workloadIdentityUser` on the writer only to
  the matching environment in the repository's pool. Grant the writer
  `roles/storage.objectCreator` with a prefix condition on the private state
  bucket and `roles/secretmanager.secretAccessor` on `mstage-bootstrap`
  alone to discover the bucket name.

Before enabling promotion, check other trust bindings, including publishers
that accept every job on `main`. Confirm the branding subject cannot assume
a deployer or publisher, write to another stage, read snapshots or overwrite
an existing object. Give recovery operators separate read access.

After the first Console build serves `/auth-error.html`, set the
[Auth0 Custom Error Page URL](https://support.auth0.com/center/s/article/Default-error-page-does-not-support-localization)
to that path on the matching dashboard origin. Check the page before switching.

Later builds update it with the Console. This keeps tenant administration outside the branding client.

### Enroll the production page template

Use New Universal Login with a verified custom domain and a plan that supports
[page templates](https://auth0.com/docs/customize/login-pages/universal-login/customize-templates).
Confirm the Console serves the reviewed branding assets. Pause the branding workflow and
other branding edits until you verify the page.

Use an operator session with [`read:branding`](https://auth0.com/docs/api/management/v2/branding/get-universal-login),
[`update:branding`](https://auth0.com/docs/api/management/v2/branding/put-universal-login)
and [`delete:branding`](https://auth0.com/docs/api/management/v2/branding/delete-universal-login)
for first-install recovery. Keep delete access out of the branding client.

From a trusted checkout in `apps/infra`, save the original theme and template
state in a private directory outside the checkout. Keep the theme unchanged
until the page passes the browser checks.

```bash
set -o pipefail
snapshot=$(mktemp -d)
tenant=$(jq -er '.prod.auth0TenantDomain' auth0/targets.json)
resource=branding/templates/universal-login
auth0 api get branding/themes/default --tenant "${tenant:?}" >"${snapshot:?}/theme.json" &&
  jq -es 'length == 1 and (.[0] | type == "object")' "$snapshot/theme.json" &&
  auth0 api get "$resource" --tenant "$tenant" >"$snapshot/page.json" 2>"$snapshot/page.err"
cat "$snapshot/page.err"
```

Continue only with a saved theme and the template error `inexistent_templates_universal_login` (HTTP 404).
Leave existing templates intact and resolve any other error before proceeding.
Generate the initial request and review the rendered HTML and its trailing stamp.

```bash
request="${snapshot:?}/request.json"
node --import tsx --input-type=module >"$request" <<'JS'
import { FileBrandingSource } from './auth0/universal-login.ts'
import { pageTemplate } from './auth0/page-template.ts'
const { theme } = await new FileBrandingSource().load('prod')
console.log(JSON.stringify({ template: pageTemplate(theme) }))
JS
jq -er '.template' "$request"
```

Check the template is still absent immediately before sending the reviewed
JSON. Keep the request with the snapshot even after a successful readback.

```bash
if ! auth0 api get "$resource" --tenant "${tenant:?}" >"$snapshot/recheck.json" 2>"$snapshot/recheck.err"; then
  grep -q 'inexistent_templates_universal_login' "$snapshot/page.err" &&
  grep -q 'inexistent_templates_universal_login' "$snapshot/recheck.err" &&
  auth0 api put "$resource" --tenant "$tenant" <"$request" &&
  auth0 api get "$resource" --tenant "$tenant" |
  jq -es --slurpfile sent "$request" 'length == 1 and .[0].body == $sent[0].template'
fi
```

Require `true` and check sign-in and signup in a fresh private window at
desktop and phone widths. Continue to theme setup only after the controls
render and the signup and sign-in links work.

#### Recover a failed first enrollment

If the first PUT or the browser check fails, compare the live page with the
exact request and confirm the original theme still matches. An absent page
already uses the default layout. Stop on drift or any other API error.

```bash
set -o pipefail
grep -q 'inexistent_templates_universal_login' "${snapshot:?}/page.err" &&
  auth0 api get branding/themes/default --tenant "${tenant:?}" |
  jq -es --slurpfile before "$snapshot/theme.json" 'length == 1 and . == $before' &&
  auth0 api get "${resource:?}" --tenant "$tenant" |
  jq -es --slurpfile sent "${request:?}" 'length == 1 and .[0].body == $sent[0].template' &&
  auth0 api delete "$resource" --tenant "$tenant" --force &&
  auth0 api get "$resource" --tenant "$tenant"
```

Expect the original template-specific 404. Reopen the Console in a fresh
private window and verify that sign-in and signup use the previous layout
and working controls before resuming branding updates.

The workflow requires a final BoxLite comment containing the SHA-256 of
the preceding markup. A missing page or mismatched stamp stops the production
update before writes. Only the operator can create or delete a template.

### Promotion checks

A fresh Console visit must redirect directly to hosted sign-in.
The browser checks sign-in and signup. In dev it follows the redirect back,
checks the expected account and reloads to confirm the session.

Production requires the same commit that passed dev.

The public production check sends no credentials. It checks the page stamp,
BoxLite mark, widget, colors, font and button position. It verifies the form
fits a 320 px phone and the illustration only appears on desktop.

If Auth0 serves a previous template, the browser retries after 5, 15, 30
and 45 seconds. An unexpected challenge, different page or stale version
fails the check.

### Verify and recover

For a read-only preview, use a clean checkout of the reviewed commit with
the stage client credentials and Form IDs in the environment. From
`apps/infra`, run

```bash
STAGE=dev node --conditions=development --import tsx auth0/sync-branding.ts --preview
```

Use `STAGE=prod` to include the production page. Expect `Would update` for each
difference. Run with `--assets` to check both stages without credentials.

Each attempt creates private, write-once objects under
`auth0-branding/<stage>/<run-id>-<attempt>/` in the GCP state bucket or AWS
stage artifact bucket. Match the tenant, commit, run and attempt when
investigating a failure.

- `before.json` records prior and intended values for the theme, Form CSS,
  English prompts and production template. It excludes Form graphs.
- `verified.json` records the final readback after the browser passes.

The job checks each resource before writing and reads every write back.
On failure it visits attempted writes in reverse order, including those
whose responses were lost. It skips restored values and reverses only
changes that still match the attempted update.

The job reports conflicts and continues checking other resources, even if
the default theme changed. SIGINT and SIGTERM interrupt browser checks
and retry delays so the job can start recovery. A hard stop can interrupt
recovery. Auth0 has no transaction across these resources.

1. Pause competing edits. Inspect the failed attempt's private snapshot and
   compare live resources with both the prior and intended values.
2. Resolve intervening edits with their owners. Check the public pages and
   preview a clean checkout of the current approved revision.
3. To finish the change, dispatch the workflow on `main`. For a planned
   rollback, restore prior values in the branding inputs and verify the
   resulting workflow. Never replay an older snapshot against a later update.
4. Removing a field or file from Git leaves the corresponding English
   override in Auth0. To restore Auth0's default, pause writes, remove the
   field from Git and compare the live field with the last verified value.
   If it matches, remove only that key from a fresh copy of the prompt's
   [English document](https://auth0.com/docs/api/management/v2/prompts/put-custom-text-by-language).
   An operator must PUT the complete remaining document, read it back and
   check the public prompt before resuming. Resolve any drift first.

Before rolling back the dashboard, [check its assets and error page](../auth0/branding/README.md#dashboard-rollback).

## Universal Login branding

Use this command for initial provisioning and tenant image changes. Once
dev or production has the `boxlite-console` theme, the command only manages
the tenant image.

Use the [protected workflow](#independent-branding-updates)
for theme, Form, page and English prompt changes.

Deploy the dashboard assets first, then preview the reviewed stage target:

```bash
npm run auth0:universal-login -- preview --stage dev
npm run auth0:universal-login -- apply --stage dev
```

The command verifies live stack identity, media types and public CORS before writes.
Review the target catalog separately from mstage before adding a new stage.
The identity check reads `/api/config` from each target's `apiOrigin` because
production serves its API at `api.boxlite.ai`.

The [production template](../auth0/branding/README.md#production-page-layout)
controls placement around the Auth0 widget. The [branding guide](../auth0/branding/README.md)
records hashes, licenses and update steps.

Prompt text lives in `auth0/branding/prompts/<language>/<prompt>.json`, one Auth0 prompt per file.
Keys starting with `_` are comments the command never sends.

Identifier First serves `login-id` and `signup-id`. Turning it off selects `login` and `signup`.
Each pair shares a heading and uses a button label for its own action.

The copy test in `auth0/universal-login.test.ts` checks both. Auth0 renders
its own default for a missing or empty text value, such as "Log in to BoxLite to continue to ..."
for `description`. To show no line, set the value to a zero-width space (`"\u200b"`), as the
login screens do.

Login and signup prompts use account instructions without promising welcome credits.
The checked-in verification and password-reset emails likewise contain no credit offer.
Billing owns credit grants.

Auth0 replaces an entire prompt and language on PUT. Both paths merge
the checked-in fields with the live document to preserve other overrides.
Removing a field from the source stops managing it and leaves its live value in place.

The copy renders on the stage's Auth0 domain (`auth.dev.boxlite.ai` for dev), not the dashboard
origin, and only to a visitor without an Auth0 session. After `apply`, run `preview` again: it reads
the tenant back and reports `already up to date` once every write has landed.
