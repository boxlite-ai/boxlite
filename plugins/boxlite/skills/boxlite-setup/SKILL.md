---
name: boxlite-setup
description: Choose and verify BoxLite Cloud OAuth, Cloud API key, or Local mode before operating a Box. Use for onboarding or an explicit mode change, not application end-user login.
---

## Install from a local marketplace

For a local installation, run `make plugin:boxlite:dist` in the BoxLite repository.
Replace `ABSOLUTE_MARKETPLACE_DIRECTORY` with the absolute path to the generated `target/plugins/boxlite-marketplace` directory.

```sh
claude plugin marketplace add ABSOLUTE_MARKETPLACE_DIRECTORY
claude plugin install boxlite@boxlite
```

Start a new session and run `/boxlite:boxlite-setup`.

## Choose a mode

Reuse the user's explicit choice, or present these three options before workload operations:

| Mode | Connection | Requirements |
| --- | --- | --- |
| Cloud OAuth | Host OAuth -> BoxLite MCP | BoxLite account and host authorization |
| Cloud API key | User key -> the same BoxLite MCP | BoxLite API key saved in Claude’s sensitive plugin setting |
| Local | Local CLI -> embedded runtime | Shell, compatible CLI, and virtualization; no cloud account |

Both cloud connections expose the same tools and follow the [cloud workflow](../boxlite/references/cloud.md).
Local is an independent [runtime workflow](../boxlite/references/local.md); never send its work to the cloud.
Never change modes, accounts, organizations, or credential sources to recover from a denial.

Record the choice privately in the project or session, outside Git and plugin files.
A cloud record contains `mode` (`cloud-oauth` or `cloud-api`) and the selected host MCP connection name, never tokens.
Without a writable project, retain the selection in the conversation.

## Cloud OAuth

You can leave **BoxLite API key** blank. Open `/mcp`, select `plugin:boxlite:boxlite`, and authorize it in the browser.

If the unused `plugin:boxlite:boxlite-api` connection reports HTTP 401 with the key blank, select that entry in `/mcp` and choose **Disable** for this project.
Verify OAuth by calling `listBoxes` on `plugin:boxlite:boxlite`.

## Cloud API key

Use this connection when the user explicitly selects API-key authentication. Open the BoxLite plugin’s settings in `/plugin`, enter the key in the masked **BoxLite API key** field, and reload the plugin.

Select `plugin:boxlite:boxlite-api` in `/mcp`. Claude sends the key from secure storage on this connection only. If the key is missing or rejected, stop and update the setting before retrying.

## Verify the selected cloud connection

Follow [cloud authentication checks](references/cloud-auth.md) on the selected connection.
Confirm the intended organization and a successful `listBoxes` response before workload operations. An empty authorized list is valid.

Stop on missing credentials or denial. Keep secrets out of chat, logs, and project files.

Existing OAuth and API key writers with effective `write:boxes` can change network policies and expose cloud ports.
Never change network settings or publish a port as a setup check.
For explicit requests follow [network settings](../boxlite/references/cloud.md#network-settings) or [public ports](../boxlite/references/cloud.md#public-ports).

## Local

Skip OAuth sign-in and leave **BoxLite API key** blank. Follow [local setup](../boxlite/references/local.md) and verify the runtime on the actual execution host.

Use only the local runtime for this mode. If Claude attempts to connect to the cloud, open `/mcp` and choose **Disable** for each BoxLite entry in this project: `plugin:boxlite:boxlite` and `plugin:boxlite:boxlite-api`.
When switching back to a cloud mode, re-enable its entry in `/mcp`.

A web-only host cannot provide Local mode: explain the missing capability and preserve the choice.

## File transfer prerequisites

Cloud file transfer needs Python 3.9+ and host shell/filesystem access.
Claude Code must load the marketplace plugin's registered upload and download tools in the current session.

Use the [file workflow](../boxlite/references/cloud.md#files) to select an existing Codex or Claude MCP connection.
The selected host owns credentials and sends MCP requests; the helper handles local bytes and host-control messages only.

If no programmatic transport is available for that connection, report file transfer unavailable without changing authentication or asking the model to copy base64.

## Continue the task

Report the selected mode, connection or runtime home, and observed setup check; keep sensitive account details private.
Resume the original task with the main `boxlite` skill after setup succeeds.
Installation, discovery, browser consent, and workload execution are separate outcomes.
