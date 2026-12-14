# Webhook Service

Every existing and new organization can use webhooks when the deployment has
[Svix](https://svix.com) configured. An organization owner can open the
portal and subscribe an endpoint without administrator setup.

The first portal request or event includes the organization ID as the Svix
application UID and the organization name as its display name. Svix creates
the application if needed and reuses the same UID for existing subscriptions.
BoxLite stores no per-organization webhook flag and needs no backfill.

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
hide the portal unless the flag is `true`.

With webhooks disabled, the API skips event delivery. Authorized requests
for portal access, application initialization and delivery attempts return HTTP 503
with `code: "webhooks_disabled"`. Retrying these calls requires the operator
to configure Svix first.

## Webhook management access

The portal and the older initialization status route use the same access check.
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
management, access to signing secrets and replay of delivery attempts.
Subscriptions can include Box and Volume events even without `read:volumes`.
The scope grants no additional access to the Volume API.

### Deployment and existing integrations

Apply the [pre-deploy migration](../migrations/README.md#migration-scripts)
`AddWebhookScope1797200000000` before deploying the API, then update the
Dashboard. The migration extends the API key permission enum without
backfilling grants. Replace any ordinary key used to open the portal with
one explicitly granted `write:webhooks`. Existing subscriptions keep working
without a portal visit. Clients that reject unknown permission values need
to accept `write:webhooks` in key responses.

## API Endpoints

### Get App Portal Access

```http
POST /api/webhooks/organizations/{organizationId}/app-portal-access
```

After checking [webhook management access](#webhook-management-access),
the API returns two credentials. Keep both values private.

```json
{
  "token": "appsk_...",
  "url": "https://app.svix.com/consumer/..."
}
```

Open `url` to manage endpoints and view delivery attempts in the Svix Consumer
App Portal. The embedded Dashboard client uses `token` and the selected
organization ID as the application UID.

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
| `reason` for platform operations | `auto_stop`, `auto_delete`, `auto_resume`, `org_suspension`, `billing_negative`, `warm_pool`, `ci_runner` |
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

Use the Svix Play webhook debugger during development:

1. Set up a webhook endpoint pointing to your Svix Play URL
2. Send test webhooks using the `/send` endpoint
3. Check the Svix dashboard for delivery status
4. Monitor delivery attempts through the API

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
