# Shared cloud operations

Both cloud authentication modes use the BoxLite MCP service and the tools discovered on the selected connection.
The selected credential determines the granted permissions. Lifecycle and execution use native MCP; the packaged file helper calls the existing MCP file tools programmatically.

## Create and execute

Discover the tools on this connection and read their live schemas before calling them.
The hosted inventory has 15 logical names. Use the host's advertised spelling.

| Task | Tools |
| --- | --- |
| Boxes | `createBox`, `listBoxes`, `getBox`, `startBox`, `stopBox`, `removeBox` |
| Execution | `startExecution`, `getExecution` |
| Files | `uploadFiles`, `downloadFiles` |
| Network settings | `updateInboundNetwork`, `updateOutboundNetwork` |
| Public ports | `prepareTunnel`, `getTunnelUrl`, `revokeTunnel` |

For example, pass this body to `createBox`:

```json
{"body":{"name":"hello-demo","image":"python","cpus":1,"memory_mib":512}}
```

Use the ID returned by `createBox` in `startExecution`:

```json
{"box_id":"RETURNED_ID","body":{"command":"python3","args":["-c","print('hello')"],"timeout_seconds":30},"wait":true,"wait_timeout_seconds":60}
```

Require false `isError`, true `complete`, zero `exit_code`, and the expected output.
A guest failure can arrive through successful MCP transport; report it accurately.
For incomplete output, retain the execution ID and inspect `getExecution`; never repeat a write blindly.

## Files

Use Python 3.9+ on the host and the exact configured MCP connection name and Box ID.
Supply absolute paths on both ends. Keep archive bytes inside the transfer tools.

### Claude Code

Use the BoxLite tools from the current session. Replace `SELECTED_CONNECTION` with the complete MCP connection name verified during setup for the user's chosen mode.

| Tool | Arguments |
| --- | --- |
| `mcp__boxlite__upload` | `{"connection":"SELECTED_CONNECTION","box_id":"BOX_ID","local_source":"/home/user/report.csv","remote_destination":"/workspace/report.csv"}` |
| `mcp__boxlite__download` | `{"connection":"SELECTED_CONNECTION","box_id":"BOX_ID","remote_source":"/workspace/report.csv","local_destination":"/home/user/new-download"}` |

Claude applies its current permission mode and rules to the requested operation, connection, Box and paths.
Configure tool rules on these two transfer tools. An authorized directory transfer covers its contents.

After authorization, the plugin runs Python for local archive I/O and calls the selected connection's `uploadFiles` or `downloadFiles` directly.
Claude receives a short receipt. Claude Code can retain large downloads in its private session storage.

The worker accepts a saved result only when it can identify a single matching download on this connection in the current session during the call. If the transfer tools or selected connection are unavailable, report that to the user.

### Codex

Use the packaged helper with the selected server in the Codex app-server configuration.
Resolve `SKILL_DIR` to this installed skill.

For Marketplace transfers select `codex_apps` only when the installed BoxLite connector is the intended connection.
The helper checks `boxlite.uploadFiles` or `boxlite.downloadFiles` against the connector ID in the installed plugin's `.app.json`.
Dedicated servers advertise bare names and need no descriptor.

The helper reads every catalog page on the selected thread before sending files.
If discovery fails or ownership is ambiguous, stop and verify the installation and selected connection.

```sh
python3 SKILL_DIR/scripts/transfer.py --host codex --server SELECTED_SERVER upload --box BOX_ID --source /absolute/reviewed-source --destination /workspace/new-release
python3 SKILL_DIR/scripts/transfer.py --host codex --server SELECTED_SERVER download --box BOX_ID --source /workspace/new-release/. --destination /absolute/new-download
```

### Transfer results

A successful transfer returns a receipt with `status: completed`. The Codex command also exits with code zero.

Upload requires the existing server's `HTTP 204` acknowledgment; an empty or unexpected tool result leaves completion unknown.
It makes one file-tool call and does not download files again or compute a checksum.

For HTTP 403, check the selected connection's permissions. BoxLite Cloud requires `write:boxes` for both uploads and downloads.

Invalid arguments, missing resources and Box state conflicts have specific messages. If a download exceeds the MCP response limit of 8 MiB, select fewer or smaller files.

The helper never retries, changes credentials or leaves a transfer-ticket cache; after a failure, inspect possible destination effects before a new attempt.

Uploads include the selected directory’s contents, including hidden files. Symbolic links travel as links, preserving their target text.

Codex and Claude stop an upload before calling MCP if its tar archive would exceed 8 MiB, including headers and padding. This limit applies before Base64 encoding.

Downloads preserve GNU sparse files from the Box. The helper writes the stored data ranges and recreates holes without imposing a limit on the file's logical size.

Downloads require a new local directory, an existing parent and a filesystem that supports atomic directory placement.
The helper writes with private permissions and places the directory at the requested path only after the full archive has been written.

If the parent moved during placement, the helper reports that the download was written and the requested path changed.

A guest source ending in `/.` downloads directory contents. Other paths retain the directory name.

A single-file upload can name a destination file and follows the server's overwrite behavior.
Uploads and downloads preserve only the owner's read, write and execute bits (`mode & 0700`). Downloads apply these permissions after writing the regular or sparse file.

Guest mount paths such as `/tmp` may not support file transfer. Use a suitable rootfs path such as `/workspace`.

## Deploy and update

Prepare the app and identify its build/start commands, port, health path, and persistent paths.
Upload reviewed source into a new release directory under `/workspace`, then build with bounded executions.
Keep configuration and data outside release directories and never upload cloud credentials.

Verify build success before replacing the app; retain the previous release and exact process identity for rollback.
Start with explicit argv, record the execution ID, and verify guest health and a real feature.
Updates reuse the same Box and data; restore the previous known app when safe after a failed replacement, and still report failure.

## Network settings

Use `getBox` to inspect `network.inbound` and `network.outbound`.
Both tools accept a Box ID or name in `box_id`, the REST request in `body` and an optional UUID `Idempotency-Key`.
Existing OAuth grants and API keys with effective `write:boxes` can update either direction.

### Inbound

Use `updateInboundNetwork` with `mode` set to `enabled` or `disabled`.
For example, close inbound access while preserving port declarations, private tokens, domain bindings and outbound settings.

```json
{"box_id":"my-box","body":{"mode":"disabled"}}
```

Enabling can restore access to existing ports and bound domains without publishing a new port.
Use [public ports](#public-ports) to manage one service. The API rejects nonempty inbound allowlists.

### Outbound

Use `updateOutboundNetwork` to replace the outbound policy. The API requires a running Box with an existing interface and compatible runner.
For example, allow a registry on port 443 and retain a specific denial.

```json
{"box_id":"my-box","body":{"mode":"enabled","allow_net":["packages.example.org:443"],"deny_net":["192.0.2.1"]}}
```

| Field | REST behavior |
| --- | --- |
| `mode` | Required. `disabled` suspends interface traffic including DNS and inbound without changing the inbound setting. |
| `allow_net` | Optional. With `enabled`, omission and `[]` both remove allowlist restrictions. With `disabled`, omit it or send `[]`. |
| `deny_net` | Optional. Include active denials or explicitly clear them with `[]`. Omission with active denials fails. |

Denials take precedence. The API accepts hosts, wildcard subdomains, IPs and CIDRs with optional destination ports.
Each write replaces the complete policy.

A historical `api.example.com:8443` rule may have allowed HTTP on 80 and TLS on 443. Resubmitting it grants port 8443.
When editing or restoring a policy, never infer ports or automatically copy ambiguous saved rules.

Establish the user's intended destinations and ports before resubmitting those rules.
Never drop a rule to force a request through.

Call only the requested direction and report the API response. The API decides eligibility.
Never start a Box, change the other direction or repeat an uncertain write automatically.

## Public ports

Both existing OAuth grants and API keys with effective `write:boxes` can enable inbound access, publish and withdraw public ports.
Access can outlive the grant. Keep database, admin and debug ports private.

Use the selected organization and Box ID or name. Guest ports must be integers from 1 through 65535.

### Inspect

For an existing URL use only `getTunnelUrl` with `box_id` and `port`.
Members can inspect without publishing, waking the Box or extending activity.
A 404 can mean absent, revoked, private or inbound-disabled access.

Report the returned `uri` separately from service health.
Opening the URL can wake the Box and incur costs. Check reachability and a feature only when authorized.

### Publish

An unambiguous request to make a specific Box port public establishes publication intent.
Setup, deployment and URL lookup alone grant no such permission.

Read the inbound mode with `getBox`. The API determines whether the Box can publish a port.

Before enabling inbound, warn that this can restore other public ports and bound domains.
Clarify missing permission for that exposure. Stop on refusal or uncertainty.

Follow the first applicable row. Check transport, `isError` and the returned fields before proceeding.

| Event | Next tool | Action or report |
| --- | --- | --- |
| Unknown inbound mode | Stop | Verify the Box network settings. |
| Permission missing | Stop | Clarify the requested exposure. |
| Inbound enabled | `prepareTunnel` | Skip the inbound write. |
| Inbound disabled | `updateInboundNetwork` | Send `body.mode="enabled"` once. |
| Enable confirmed | `prepareTunnel` | Record that inbound is enabled. |
| Enable denied | Stop | Report denial without publishing. |
| Enable uncertain | Stop | Inbound may be enabled. |
| Publish refused after enable | Stop | Inbound is enabled but publication failed. |
| Publish uncertain after enable | Stop | Inbound is enabled and the port may be public. |
| Publish uncertain | Stop | The port may be public. |
| Withdrawal uncertain | Stop | Withdrawal remains unresolved even after a 404. |

For port 3000, send `prepareTunnel` once with `{"box_id":"RETURNED_ID","port":3000,"body":{"isPublic":true}}`.
Require `isPublic=true` and a returned `uri`. Report refusal separately from any confirmed inbound change.

Never convert a private tunnel on conflict or roll back inbound automatically.
A lost response or server error can follow a committed write. Never repeat an uncertain PUT, POST or DELETE automatically.

### Withdraw

For an authorized withdrawal, call `revokeTunnel` with `box_id` and `port` even when stopped or inbound-disabled.
Only public declarations are affected. Use a fresh UUID `Idempotency-Key` for each new enable or withdrawal intent and none for preparation.

A fresh HTTP 204 confirms withdrawal at that instant. A replayed 204 reports history and may follow republication.
Disabled inbound can hide a declaration that will return when re-enabled.

Existing connections remain open. A racing proxy lookup can cache stale access for three seconds from its fill.

## Diagnose and clean up

Inspect Box state, recorded execution status, bounded logs, listening address, and the exact failed result.
Do not interpret a permission denial as expired login or switch MCP connections automatically.
Stop and remove only authorized explicit IDs; verify absence and report anything left behind.
