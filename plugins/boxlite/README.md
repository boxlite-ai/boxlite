# BoxLite

Create and run isolated Linux sandboxes from Codex or Claude Code. Choose a mode when you set up the plugin.

| Mode | What you need |
| --- | --- |
| Cloud OAuth | A BoxLite account and browser authorization through your host. |
| Cloud API key | A BoxLite API key configured privately in your host. |
| Local | A BoxLite CLI on the execution host, Python 3.9+, and working virtualization. |

For installation and connection checks, follow the [setup guide](skills/boxlite-setup/SKILL.md).
Once setup succeeds, use the [Box operations guide](skills/boxlite/SKILL.md) to run commands and transfer files in the selected mode.

## Cloud networking

Existing OAuth grants and API keys with effective `write:boxes` can change [network settings](skills/boxlite/references/cloud.md#network-settings), publish a guest port and withdraw it.
Enabling inbound can restore other ports and bound domains. Public access can outlive your grant.

Disabling inbound preserves your ports.

An outbound update replaces the policy on a running Box.
With outbound enabled, an omitted or empty allowlist permits destinations outside the deny list. Disabling outbound suspends the interface, including DNS and inbound traffic.

Ask for a [public URL lookup](skills/boxlite/references/cloud.md#public-ports) to inspect a port without publishing it.
Local mode has no cloud tunnels.

## Cloud file transfers

BoxLite runs Python on your computer to package uploads and unpack downloads. Directory uploads include hidden files.
Both hosts transfer file data through the BoxLite MCP connection you select.

Codex applies its shell-command permissions when it launches the bundled transfer helper.
Claude Code applies its tool permissions to each upload or download call and its arguments, including the connection, Box ID, and paths.

On Marketplace, the helper verifies the selected thread's BoxLite connector against the installed plugin descriptor before sending files.
If discovery fails, check the connection and installation before trying again.
