# Webhook Service

Every existing and new organization can use webhooks when the deployment has
[Svix](https://svix.com) configured. Owners manage one public HTTPS callback in
[Developers → Webhooks](../../../dashboard/README.md#webhook). BoxLite stores
the requested address and configures the endpoint through the Svix API.
Svix signs and delivers both event notifications and tests.

The first save or business event creates the Svix application if needed.
Its UID is the organization ID and its display name comes from the organization name.
Organizations need no manual activation or permission backfill.

## Configuration

Set `SVIX_AUTH_TOKEN` on the API. Self-hosted Svix deployments can also set
`SVIX_SERVER_URL`.

```bash
# Required: Your Svix authentication token
SVIX_AUTH_TOKEN=your_svix_auth_token_here

# Optional: Custom Svix server URL (for self-hosted instances)
SVIX_SERVER_URL=https://your-svix-instance.com
```

`GET /api/config` returns `webhooksEnabled: true` when the API has a nonblank
`SVIX_AUTH_TOKEN`. This flag reports deployment configuration. It does not
check Svix connectivity or disclose the token or server URL. Clients should
hide callback settings unless the flag is `true`.

With webhooks disabled, the API skips event delivery. Authorized requests
for callbacks, portal access, initialization and delivery attempts return HTTP 503
with `code: "webhooks_disabled"`. Retrying these calls requires the operator
to configure Svix first.

## Webhook management access

Callback routes and the initialization status route use the same access check.
Unauthenticated requests receive HTTP 401. Authenticated callers without
access receive HTTP 403 before the API contacts Svix.

| Credential | Access to the selected organization |
| --- | --- |
| Signed-in user, including a system administrator | Must be an owner of the organization. |
| Organization API key | Must belong to the organization and explicitly hold `write:webhooks`. |
| System administrator API key | Can access any organization regardless of its scopes. |

Only a signed-in owner can grant `write:webhooks` when creating a key.
For a dedicated key, send `{"name":"subscriptions","permissions":["write:webhooks"]}`
to `POST /api/api-keys`. Existing keys retain their grants. Omitting
`permissions` or sending an empty array excludes this scope. Custom roles
cannot include it and API keys cannot delegate it. Demoting an owner revokes
their keys that carry this scope.

**This scope exposes organization-wide event data.** It allows endpoint
management, access to the signing secret and signed test deliveries.
Subscriptions can include Box and Volume events even without `read:volumes`.
The scope grants no additional access to the Volume API.

### Deployment and existing integrations

Apply the [pre-deploy migrations](../migrations/README.md#organization-webhooks)
before deploying the API. Deploy the Dashboard after all API replicas are updated.
Keep the existing `ENCRYPTION_KEY` and `ENCRYPTION_SALT` values consistent
across API replicas. No additional webhook environment variables are required.

Owner sessions and organization keys calling `POST /app-portal-access` receive
HTTP 403. Migrate those callers to the callback routes below. Previously issued
portal credentials remain valid until Svix expires or revokes them. Check for
outstanding credentials if you need to prevent out-of-band endpoint changes.

On first read, BoxLite imports a single compatible endpoint without replacing
its ID or signing key. Multiple endpoints, disabled endpoints, filters, channels,
custom headers and incompatible URLs require operator review. BoxLite leaves
those subscriptions in place. Verify the intended destination and resolve
the conflict in Svix before retrying.

## API Endpoints

### Organization callback

All routes in this table are relative to `/api/webhooks/organizations/{organizationId}`.

| Method and path | Behavior |
| --- | --- |
| `GET /callback` | Read the configuration and synchronization status. |
| `PUT /callback` | Send `{"url":"https://events.example.org/boxlite"}` to create or replace the address. |
| `POST /callback/test` | Queue a signed test for the active callback. HTTP 202 includes a `testId`. |
| `GET /callback/tests/{testId}` | Read the result for this organization and callback revision. |
| `GET /callback/signing-secret` | Reveal the active endpoint's secret for signature verification. Treat the returned `key` as a credential. |
| `GET /callback/messages` | Return up to ten recent messages for the active endpoint to the Dashboard. |
| `DELETE /callback` | Remove the managed endpoint and local configuration. HTTP 204 confirms removal. |

Use a public HTTPS URL up to 2,048 characters without credentials or a fragment.
Protect callback URLs as they may contain private query parameters. Saving an edit
patches only the URL of the existing endpoint. The organization ID is the
primary key in `organization_webhook`. BoxLite encrypts both the requested
and last confirmed addresses using the API encryption service.

| Status | What to do |
| --- | --- |
| `unconfigured` | Save the first address. |
| `active` | Svix confirmed the saved URL. Send a test to verify receipt. |
| `pending` | The save returns HTTP 202. Poll the configuration while BoxLite retries. The previous `appliedUrl` may still receive events. |
| `failed` | Check the URL and save again. |
| `conflict` | Have an operator review the existing subscriptions. |

BoxLite saves pending intent before contacting Svix. A renewable Redis lease
serializes operations per organization. The worker scans due rows every 30 seconds,
rechecks the revision under the lease and retries transient failures with backoff
up to eight attempts. The stable endpoint UID and idempotency key protect retries
when an acknowledgement is lost.

For the Dashboard's message list, the API uses the organization's saved
endpoint ID to request the ten most
recent [endpoint messages](https://www.postman.com/svixdev/svix/request/gbsybhg/list-attempted-messages)
from Svix. Each message appears once across retries. The response includes
delivery status, event type, message ID, timestamp and any available Box or
Volume ID and state transition. The API keeps raw payloads and Svix credentials
off the client. BoxLite stores no message history. A history lookup can fail
independently of a test or URL edit.

Tests use the Svix endpoint example operation with `svix.ping`. The receiver
should verify the signature and acknowledge the test payload `{"success":true}`
with a 2xx response. BoxLite allows one test per organization every 10 seconds.
Poll for `pending`, `success` or `failed` and inspect
`httpStatus` and `durationMs` when available. BoxLite omits response bodies.
Test IDs expire after five minutes and become invalid when the configuration changes.

BoxLite queries Svix by message ID and checks the endpoint and destination.
An empty result means the test is pending. A new message can take a few
seconds to appear in Svix, so an upstream "not found" also counts as pending
during the first 15 seconds after the test was sent. Polling does not extend
this window. An upstream "not found" after it ends returns HTTP 404 and the
client should stop polling.

| Response | Meaning | Client action |
| --- | --- | --- |
| `200` with `pending` | No final result yet, or Svix cannot see the new message yet. | Keep polling the same test ID. |
| `200` with `success` or `failed` | Final delivery result. | Stop polling. |
| `404` | Unknown or expired test ID, a callback revision other than the tested one, or Svix still has no record 15 seconds after the send. | Stop polling. Send a new test if needed. |
| `503` | Svix rejected the lookup with another error, timed out or is unreachable. | Retry the same GET with the original test ID. Sending another POST creates a new delivery. |

Operators can use the test ID to find the upstream status code and lookup
duration in API logs. Logs never include callback URLs, keys or response bodies.

### Get App Portal Access

```http
POST /api/webhooks/organizations/{organizationId}/app-portal-access
```

This operation requires a system administrator API key.
The API returns two credentials. Keep both values private.

```json
{
  "token": "appsk_...",
  "url": "https://app.svix.com/consumer/..."
}
```

The API requests the [Svix capabilities](https://docs.svix.com/app-portal#app-portal-capabilities)
`ViewBase`, `ManageEndpoint` and `CreateAttempts`. Svix sets the default
credential lifetime of seven days. Revoking a BoxLite key stops new portal
requests with that key. Already issued portal credentials expire separately.

### Older SDK clients

Clients can skip both initialization calls. Under
`/api/webhooks/organizations/{organizationId}`, the following routes remain
available for compatibility.

| Route | Behavior |
| --- | --- |
| `GET /initialization-status` | Requires webhook management access. Finds or creates the Svix application and returns its ID and timestamps. `retryCount` is zero and `lastError` is null. Returns 404 when Svix is disabled. |
| `POST /initialize` | Lets a system administrator ensure the Svix application exists. This call grants no permission. |

Manual sends, delivery attempt queries and service status also require a system administrator.

### Send Custom Webhook

```http
POST /api/webhooks/organizations/{organizationId}/send
```

**Request Body:**

```json
{
  "eventType": "box.created",
  "payload": {
    "message": "Hello from BoxLite!",
    "timestamp": "2025-01-01T00:00:00.000Z"
  },
  "eventId": "optional-unique-id"
}
```

Sends a custom webhook message to all configured endpoints for the specified organization.

### Get Message Delivery Attempts

```http
GET /api/webhooks/organizations/{organizationId}/messages/{messageId}/attempts
```

**Response:**

```json
[
  {
    "id": "msg_attempt_123",
    "status": 200,
    "response": "OK",
    "timestamp": "2025-01-01T00:00:00.000Z"
  }
]
```

Returns the delivery attempts for a specific webhook message, including delivery status and response details.

### Get Service Status

```http
GET /api/webhooks/status
```

**Response:**

```json
{
  "enabled": true
}
```

Returns whether the webhook service has a configured Svix client. This route
requires a system administrator.

## Automatic Events

The service automatically sends webhooks for the following events:

### Box Events

- `box.created` - When a box is created
- `box.state.updated` - When box state changes

### Snapshot Events

- `snapshot.created` - When a snapshot is created
- `snapshot.state.updated` - When snapshot state changes
- `snapshot.removed` - When a snapshot is removed

### Volume Events

- `volume.created` - When a volume is created
- `volume.state.updated` - When volume state changes

## Webhook Payload Format

All webhooks include event-specific data relevant to the resource being updated.

### Example Box Created Payload

```json
{
  "id": "box-uuid",
  "organizationId": "org-uuid",
  "state": "STARTED",
  "class": "SMALL",
  "createdAt": "2025-01-01T00:00:00.000Z"
}
```

### Example Box State Updated Payload

An idle timeout starts a stop operation. The first notification can identify
the platform and its reason.

```json
{
  "event": "box.state.updated",
  "timestamp": "2025-01-01T00:00:01.000Z",
  "id": "box-uuid",
  "organizationId": "org-uuid",
  "oldState": "started",
  "newState": "stopping",
  "actorKind": "platform",
  "reason": "auto_stop",
  "updatedAt": "2025-01-01T00:00:00.000Z"
}
```

Both fields are optional. A user stop can carry only `actorKind: "user"`.
A creation timeout can carry only `reason: "create_timeout"`. A later Runner
report for `stopping` → `stopped` can omit both. Treat each notification
independently and allow new reason codes.

| Field | Known values |
| --- | --- |
| `actorKind` | `user`, `admin`, `platform` |
| `reason` for platform operations | `auto_stop`, `auto_delete`, `auto_resume`, `org_suspension`, `billing_negative`, `warm_pool`, `ci_runner`, `agent_start`, `member_joining` |
| `reason` for specific transitions | `create_timeout`, `warm_pool_claim`, `checkpoint_restored`, `checkpoint_import_failed`, `checkpoint_cancelled` |

Claiming a running Box from the warm pool produces a `started` → `started`
notification with `warm_pool_claim`. Deleting a Box during checkpoint import
can produce `checkpoint_cancelled` before destruction begins.

### Example Snapshot Created Payload

```json
{
  "id": "snapshot-uuid",
  "name": "my-snapshot",
  "organizationId": "org-uuid",
  "state": "ACTIVE",
  "createdAt": "2025-01-01T00:00:00.000Z"
}
```

### Example Volume State Updated Payload

```json
{
  "id": "volume-uuid",
  "name": "my-volume",
  "organizationId": "org-uuid",
  "oldState": "CREATING",
  "newState": "READY",
  "updatedAt": "2025-01-01T00:00:00.000Z"
}
```

## Development

### Adding New Event Types

1. Add the event type to `webhook-events.constants.ts`
2. Create an event handler in `webhook-event-handler.service.ts`
3. Use the `@OnEvent()` decorator to listen for the event
4. Define the payload structure for the new event type
5. Add the events to the `openapi-webhooks.ts`
6. Generate the openapi spec
7. Upload the new schema to the Svix dashboard

### Testing

Use a development organization and a receiver you control. Save the receiver
in **Developers → Webhooks** and select **Test**. Verify the signature on the
raw request body with the signing secret. Confirm that the reported HTTP status matches
the receiver's response.

### Local Development

For local development without Svix:

1. Leave `SVIX_AUTH_TOKEN` unset or empty
2. The service will log warnings but continue to function
3. Event handlers will skip webhook delivery when disabled
4. Check that `GET /api/config` returns `webhooksEnabled: false`

## Dependencies

- `svix` - Official Svix JavaScript SDK
- `@nestjs/event-emitter` - Event handling
- `@nestjs/common` - Core NestJS functionality

### Event Flow

1. System event occurs (e.g., box created)
2. Event emitter publishes the event
3. Webhook event handler catches the event
4. Handler calls webhook service to send webhook
5. Service delivers webhook through Svix
6. Delivery status is tracked and available via API
