## TL;DR

The agent API groups Box-owned agents, submitted turns, and interaction across Rust, Python, Node.js, Go, C and the CLI.

## Details

`Agents` is the Box-owned collection. `agents.create("opencode", options)`
selects an implementation and returns an `Agent` instance; `agents.get(agent_id)`
looks up that instance. Each agent owns its conversation and configuration;
turns represent submitted work. The create argument selects an implementation,
while `agent_id` identifies a created instance.
Use agent methods to send work and handle requests, and turn methods to observe,
steer or interrupt that work. See [the failure contract](#failure-contract) for
operation availability.

### Hosted API

The hosted API exposes thirteen Agent operations. Each operation requires
`write:boxes` and access to the Box in the caller's organization.
Cloud JSON requests have a 100 KB limit.

Agent requests wait for automatic resume when enabled. A stopped Box with
automatic resume disabled returns HTTP 409 before the Runner receives the call.

The three [conversation reads](#conversation-reads) and the
[models read](#models-and-effort) are the exception. They answer HTTP 409
unless the Box is running, never start one, and do not count as activity.

Creating an agent, sending or steering a turn, and responding to a request
require billing admission. A billing block returns HTTP 403 with
`insufficient_balance` before the API forwards the operation. A running Box
still accepts requests to close an agent or interrupt a turn.

For a created agent or turn, resolve the `Location` header against the request
URL. For example, a POST to the Box's `/agents` collection can return
`agents/ses_example` as the new resource's relative path.

Keep the events subscription open
while a turn runs to keep the Box active for AutoStop. Disconnecting stops
observation and the turn can continue until the Box stops.

If the proxy loses
the runner before a mutation returns headers, its 503 response reports an
unknown outcome. Check the agent or turn state before submitting more work.

### API by purpose

| Purpose | Rust | Python | Node.js | Go |
|---|---|---|---|---|
| Namespace | `box.agents()` | `box.agents` | `box.agents` | `box.Agents()` |
| Agents | `agents.create/get`, `agent.close` | Same | Same | `Create/Get`, `Close` |
| Work | `agent.send/get_turn`, `turn.wait` | Same | `send/getTurn`, `wait` | `Send/GetTurn`, `Wait` |
| Events | `agent.events`, `turn.events` | Same | Same | `Events` |
| Interaction | `turn.steer/interrupt`, `agent.requests/respond` | Same | Same | `Steer/Interrupt`, `Requests/Respond` |
| Read-only state | `agent.state/config/capabilities()`, `turn.state()` | Properties | Properties | `State/Config/Capabilities()` |
| Conversation reads | `agent.get_state`, `agent.items`, `agents.list` | Same | `getState`, `items`, `list` | `GetState`, `Items`, `List` |
| Models | `agent.models` | Same | Same | `Models` |

Rust exposes the session ID through `agent.id()`. The hosted create response
contains the session ID and a `Location` header.

Python exposes both async and synchronous handles, including `SimpleBox`,
`SyncBox` and `SyncSimpleBox`. Node exposes the namespace on native `JsBox`
and `SimpleBox`. Each SDK retains its error conventions.

### Models and effort

`agent.models()` lists the models an agent can switch to, and `agent.send`
switches with it ([design #4038](https://github.com/boxlite-ai/boxlite/issues/4038)):

```python
models = await agent.models()
# [{"id": "openai/gpt-6.2-sol", "name": "GPT-6.2 Sol", "reasoning_levels": ["default", "low", "high"]}, …]
options = AgentSendOptions(model="openai/gpt-6.2-sol", reasoning="high")
turn = await agent.send("Find the race condition", options)
```

- **Lasting:** both options apply to this turn and later ones. An agent read afterwards reports them in its `config`.
- **Omitted:** the agent keeps its model and effort. A different model without `reasoning` starts at its own default. Codex knows no default for a model it does not list, so that one keeps the effort.
- **Busy:** a different model or effort returns `InvalidState` (HTTP 409) while a turn runs or waits. Naming the current one always works.
- **Unknown:** OpenCode refuses a model or effort that it does not list with `InvalidArgument`. Codex passes on a model it does not know.
- **Same provider:** the list holds only the models of the agent's current provider.
- **Failed send:** the switch comes first, so a send that fails afterwards can leave the new model selected.

The hosted route is `GET …/agents/{agent_id}/models`. In a Box that the
Dashboard started, its key decides what the list holds:

| The Box runs on | Listed | Another model |
|---|---|---|
| A Claude Code subscription | The model selected for this Box | Start another workspace to use a different model |
| Another personal account | The models of the account that the agent can run | Refused by the agent or the provider |
| A [named key](../../apps/api/README.md#named-keys-and-recovery) | The one model of the key | HTTP 409 before the Runner receives it |
| Neither | What the agent reports | Refused by the agent |

### Conversation reads

Three reads let a client show a conversation it did not start, or show it again
after a reload. Each one asks the agent inside the Box. Its conversation stays in that Box
([design #3856](https://github.com/boxlite-ai/boxlite/issues/3856)).

| Read | Hosted route | Returns |
|---|---|---|
| `agents.list(agent)` | `GET …/agents?agent=` | Conversations of one implementation, newest first, without subagents |
| `agent.items()` | `GET …/agents/{agent_id}/items` | Messages, reasoning, tool calls, plans and compactions, newest first, and how each turn ended |
| `agent.get_state()` | `GET …/agents/{agent_id}/state` | Status, active turn, queued turns and pending requests now |

```python
page = await agent.items()
while page["next_page_token"]:
    options = AgentPageOptions(page_token=page["next_page_token"])
    page = await agent.items(options)
```

`agents.list` and `agent.items` take a page size of 1 to 100, by default 50.
A page may hold fewer entries, or none, and still have a next page; only a null
`next_page_token` ends the list. A token whose position is gone returns
`InvalidArgument`: read again from the newest page.

An item looks the same for every agent. Its `status` is `pending`, `in_progress`,
`completed` or `failed`, and its tool `kind` uses the
[Agent Client Protocol](https://agentclientprotocol.com/protocol/tool-calls) names.

File changes carry patches. This is a running shell call:

```json
{"id": "msg_2:call_7", "turn_id": "msg_1", "parent_id": null,
 "type": "tool_call", "status": "in_progress", "text": null,
 "tool": {"name": "shell", "kind": "execute", "title": "cargo test",
          "input": {"command": "cargo test"}, "output": null, "changes": []},
 "plan": null, "error": null, "truncated": false}
```

Each page also has `turns`, newest first: how the turns of its items stand
([design #3946](https://github.com/boxlite-ai/boxlite/issues/3946)). Here the
user stopped one turn while another message waits:

```json
"turns": [
  {"id": "msg_5", "status": "queued", "text": "Then fix them", "error": null},
  {"id": "msg_1", "status": "cancelled", "text": null, "error": null}]
```

- `id` is the `turn_id` of its items, and `error` tells why a `failed` turn failed.
- A `queued` turn has no item yet, so its message is in `text`. Only the newest
  page lists these: the next 100 to run, in at most 256 KiB. `queued_turn_ids`
  in the state holds every ID.
- A turn that waits for a person is `running` here; the state holds its requests.
- A turn is listed once, on the page with its newest item. An older page that
  does not hold the turn's end says `unknown`. That happens when a message
  joined the turn and the page ends between the two.
- A completed turn can hold failed tool calls.

To follow a turn, read again on a timer:

1. Read `items` back to the oldest unfinished item you hold, or `running` turn,
   or to the newest item when all are final.
2. Replace your items from there to the newest with the ones just read. An item
   keeps its `id`, so nothing appears twice. If that item is not found, replace
   the whole list.
3. Replace all `queued` turns with those of the newest page, and every other
   turn when a page lists it again.
4. Read the state. Keep reading while `status` is `busy` or `unknown`, even when
   `active_turn_id` is null. When it turns `ready`, read once more back to the
   newest item that was final before the turn began.

Text appears when the agent saves it, not token by token. An unfinished item
whose turn has ended reads as `failed`.

`ready` can come early for one case: an OpenCode turn that has added more than
1,000 messages. Read on more slowly while the conversation is on screen.

On a hosted Box, only the three reads leave a stopped Box alone. `agents.get`
counts as activity and can resume the Box, so get the handle once and keep it
while you poll. Each `boxlite agent` command gets it again.

Sizes are bounded, because the agent in the Box controls the content:

- A string field holds at most 64 KiB, an item 512 KiB and a page 2 MiB.
- The items of a page take at most 1 MiB, and the error of a turn 1 KiB.
- An item, turn or parent ID over 1 KiB reads as its SHA-256 hash, so it stays
  stable and unique.

An item read, or a state read from OpenCode, fails with `Network` after 60 s.

`truncated` marks an item that lost content: its last patches go first and read as null, then
its longest text is shortened.

Codex differs in these ways:

- `agent.items` shows a tool call only once it finishes, because Codex saves it then.
- `agents.list` shows a conversation only after its first message.
- `agent.get_state` never lists requests, because these agents never wait for
  approval. `queued_turn_ids` is empty too: a queued send waits in BoxLite.
- `active_turn_id` is null for a thread that Codex cannot page. `agent.items`
  then reads the whole thread, up to 64 MiB. A larger one ends the connection
  that the agent's event streams share.
- `agent.items` asks Codex for `page_size` records at a time, at most 50. Use a
  smaller page if large items reach the same 64 MiB limit.
- `turns` never holds a `queued` turn, for the same reason as `queued_turn_ids`.
  A turn behind the newest 1,000, or in a thread whose turns Codex cannot page,
  reads `unknown`.

### What a Codex agent can do in its Box

Codex runs commands without a sandbox of its own, because the Box is the boundary
([design #3929](https://github.com/boxlite-ai/boxlite/issues/3929)). Its sandbox would block the
network and leave some failed commands out of `agent.items`. An agent can do whatever the user that
runs Codex can do:

- **Become root:** the BoxLite agent images give their user `sudo` without a password.
- **Change any writable file:** this includes the Codex settings, login and history in `CODEX_HOME`,
  so the history is not an audit log.
- **Use the network of the Box:** limit it with the outbound rules of the Box. Codex still needs its
  model provider, so commands can reach that address too.

After you upgrade BoxLite, an agent that already runs keeps the Codex sandbox until its Box restarts.

**Do not share a project as writable with an agent you do not trust.** Files it changes can run on
your computer, or in another Box that mounts the same volume:

```
agent changes .git/config -> you run "git status" outside the Box
                          -> Git runs the command set in core.fsmonitor
```

A diff does not show changes inside `.git`. Use one of these setups instead:

| Setup | Protects your files | Limit |
|---|---|---|
| Share the project read-only and clone it to a folder inside the Box | Yes, even from root | Copy a patch out and read it before you apply it |
| Share a local folder writable and mount its `.git` read-only over it | Only that `.git`, and only in a Box without `CAP_SYS_ADMIN` | Other files can change, and the agent cannot commit |

Privileged Boxes have `CAP_SYS_ADMIN`, so root can unmount `.git` there. Use the first setup.

### Failure contract

Rust, Python, Node.js, C and Go support the operations listed in
[OpenCode on a local runtime](#opencode-on-a-local-runtime). The
[CLI commands](#cli-commands) cover creation, inspection and control.
SDKs using a REST runtime send their calls to the Box REST API.

| SDK | Error behavior |
|---|---|
| Rust | `Err(BoxliteError::Unsupported(…))` naming the operation or option; no panic |
| Python | `UnsupportedError` on awaiting operations or reading a property |
| Node.js | Rejected operation promises; synchronous getter/event errors |
| Go | Calls/getters return typed core `*Error` values and no result on failure; invalid arguments fail before submission; canceled calls return the context error |
| C | Invalid arguments return `InvalidArgument` synchronously without a callback; accepted async calls return `Ok` and deliver core errors through the drain callback; getters return core errors synchronously |
| CLI | `boxlite agent …` reports the error on stderr and exits with code 1 |

An unsupported event opening returns an error. Python and Node.js report it from
`opened()` and the first read. Rust fails when its
future is awaited; Go returns a nil stream with an error. C delivers an open
failure through `on_open` with a null handle.

Unsupported calls do not return an agent or turn. C getters clear output pointers
on failure.

### Claude Code in a provisioned Box

Start a Claude Code chat from the Dashboard with a connected subscription.
The API installs Claude Code 2.1.352 and provides a Box-scoped relay grant.
The subscription credential stays at the relay.
Signing in through the interactive terminal opens a separate conversation.

Use the ID from the chat, including its `claude_` prefix, to continue it from an SDK.

```python
page = await box.agents.list("claude")
agent = await box.agents.get(page["agents"][0]["id"])
state = await agent.get_state()
history = await agent.items()
```

The Box needs Python 3 with SQLite, the `boxlite` user and the provisioned CLI.
The supervisor accepts connections on a private Unix socket in the Box.

```text
SDK → Box exec → supervisor → Claude Code → relay
                       ↓           ↓
                turn index    native transcript
```

| Operation | Claude Code behavior |
|---|---|
| `agents.create("claude", options)` | Uses the selected model and an absolute working directory, defaulting to `/workspace`. |
| `agent.send` | Runs one turn at a time. Up to 16 follow-ups can wait. Reject mode refuses a busy session. |
| `agent.requests`, `agent.respond` | Match each question or tool approval by request ID. Only an explicit permission response can approve the requested call once. |
| `turn.steer` | Sends a priority message to Claude. Only one steering message is accepted per turn. After a handoff, queue the next message instead. |
| `turn.interrupt` | Stops the active agent process. A denied tool call can leave the turn running. |
| `agent.events`, `turn.events` | Live only. Text deltas carry `itemId` and `delta` under `claude.text.delta`. Read state and items after a disconnect or buffer overrun. |

If the launcher [selected another agent](../../apps/api/README.md#continue-on-another-agent), exhausting every
eligible Claude subscription can transfer a turn to Codex or OpenCode. The Box and `claude_` ID stay the same.
The new agent gets the outstanding task and redacted conversation context in a new native session.
The Box keeps a private sanitized transcript of up to 32 MiB and inlines up to 32 KiB of recent context.
Tool arguments, results and pending approvals stay out of the handoff. The history marks the switch.
Subsequent turns use the selected fallback model. A failed sign-in does not switch agents.

With automatic fallback enabled and no handoff, Claude Code can wait up to seven days for a
confirmed subscription reset. The turn stays active and emits `claude.quota.wait`
with `resetAt` in Unix seconds. Each retry pulse checks the Box grant and keeps
the Box awake while the relay confirms the wait. If usage clears early, new requests can proceed.
The CLI retries an already waiting request at its original deadline. Revoking the grant stops the wait.

```text
Write approved → Write completes → next model request refused
                                   ↓
                         wait for reset → retry that request
```

The completed Write and its approval stay in the same turn. Interrupt the turn
to stop waiting. Sending a new queued message during the wait cancels the
waiting turn and continues with the queue. Reject mode leaves the wait intact.

Leaving the page keeps work running. After a supervisor restart, interrupted
and queued turns read as cancelled. Check files before sending more work.
The next prompt resumes the saved native session by UUID.
Opening history never submits a prompt.
Retry keys, custom tool configuration, reasoning changes, synchronous state
and `agent.close` are unsupported.

### Codex on a provisioned Runner

On a GCP Runner with managed Codex installed, create a fresh Linux
amd64 Box using the BoxLite agent base image. The Runner mounts its local Codex
installation and launch scripts read-only at boot.
The managed entry point is `/opt/boxlite/agents/codex/bin/codex`.
Its package manifest locates the execution server, code-mode host, Bubblewrap and ripgrep.
A privileged user can change the mount inside the Box after startup.

Managed OpenCode and Codex share one mount at `/opt/boxlite/agents`.
Keep user volumes outside this directory and its ancestors. On x86_64
libkrun Runners with nine baseline devices and eleven MMIO slots, this
leaves room for one user directory volume. An
existing Box without this mount must be recreated. The image needs a
writable home, a CA trust store, `sh`, standard core utilities
and readable `/proc`. The managed package includes a readiness probe
for images without `curl`. The service and SDK share a boot-specific token in
`/dev/shm/boxlite-codex`. History lives in `CODEX_HOME`, which defaults to
`$HOME/.codex`. If `HOME` is unset or empty,
the Agent shell looks up the effective UID in `/etc/passwd`.
A Codex installation on PATH does not override the
managed release.

Configure the model and credentials inside the Box before starting work.
Codex can use an existing login or a configured provider. For Secret
forwarding, configure a Responses provider with `env_key` naming the Box
variable that contains the placeholder and allow outbound access to that
provider. Creating an Agent does not check the provider balance or login.

```python
agent = await box.agents.create("codex")
events = agent.events()
try:
    await events.opened()
    turn = await agent.send("Summarize this project")
    agent_id = turn.state["agent_id"]
    async for event in events:
        if event["turn_id"] != turn.state["id"]:
            continue
        if event["kind"] == "item/agentMessage/delta":
            print(event["data"]["delta"], end="", flush=True)
        if event["kind"] == "turn/completed":
            break
    result = await turn.wait()
finally:
    await events.aclose()
```

The stream can include intermediate commentary. Read `result["text"]` for
the final answer and check `result["status"]` and `result["error"]` for a
failed turn.

- A rejected request fails Create or Send directly.
- A timeout while waiting leaves the turn running.
- Use `turn.steer(text)` to add input or `turn.interrupt()` to request
  cancellation, then wait for the outcome.
- An OpenCode turn that was still queued has no outcome: reading it gives `NotFound`.

While the live connection is tracking a running turn, a provisional
`interrupted` history entry does not end the wait. Once the service reports
completion, the next history read can confirm cancellation.

To resume a saved Codex thread, call `await box.agents.get(agent_id)` on
the Box that holds its history. After a disk migration or checkpoint restore,
use the destination Box and the same agent ID, even if the Box ID changed.
The destination Runner must provide Codex under `/opt/boxlite/agents`. Disk
restore and migration use the destination installation even for archives
created with an older Agent bundle. On first use, Codex replaces a legacy
`$CODEX_HOME/boxlite.token` file containing 64 lowercase hexadecimal digits
and a newline with a link to a fresh in-memory service token. It refuses
unexpected file contents and links to other paths.

Each Box starts its own service. Anyone authorized to read the destination
Box can access the history copied with its disk. Only threads saved before
the disk was captured can be recovered from that copy.

The `codex_` prefix selects the service. An empty thread may not survive a
restart. If the thread is missing, Python raises `boxlite.errors.NotFoundError`
and the REST endpoint returns HTTP 404.

If a Codex protocol request times out after 30 seconds, the adapter closes
the connection and its event streams. A shorter caller-side wait timeout
leaves the connection open.

`get_state`, `items` and `list` reads that time out fail alone and leave the
connection open.

- If `thread/start` times out during `box.agents.create("codex")`, creation
  may have succeeded. The SDK received no Agent ID, so it cannot reopen
  that thread by ID. Retrying Create may create a second thread.
- If you already have the Agent ID, call `await box.agents.get(agent_id)`
  and open a new stream. The task may already have run. Check the turn by
  ID if known before deciding whether to send again.

The internal WebSocket accepts up to 64 MiB per frame and per message.
Reading or resuming a long thread can exceed that limit because Codex
returns its history together. This can also prevent steering or interrupting
a turn. Start a new thread before the history grows that large.

Replay cursors, idempotency keys, interactive approval requests and
structured Send data are unsupported.

### OpenCode on a provisioned Runner

On [GCP Runners](../../apps/infra/docs/runners.md#managed-opencode-on-gcp),
the Runner adds a read-only bind for the CLI and service scripts when creating
ordinary and privileged Boxes. Recreate older Boxes to receive the bind.
On hosted Create and Get the SDK's OpenCode adapter checks the service
and starts it inside the Box when needed.

The Agent shell puts the mounted CLI first on `PATH`. If `HOME` is empty
or unset, it uses the effective user's home from `/etc/passwd`. Provide
a writable `HOME` or `XDG_STATE_HOME` when that account has no writable home.
The launcher checks for the musl loader first, then the glibc loader.
It uses bundled C++ libraries for musl. The image needs Linux x64, AVX2,
`sh`, `id`, `sed`, `tr`, `rm` and readable `/proc`.
Provide model configuration, credentials and network access as usual.

### OpenCode on a local runtime

Rust, Python, Node.js, the CLI, C and Go calls on a local runtime forward agents to OpenCode 2.2 inside the Box
([design #2227](https://github.com/boxlite-ai/boxlite/issues/2227)). BoxLite installs
nothing: the Box must already provide `opencode` 2.2.2 and `sh`, plus the provider
configuration and keys OpenCode reads, such as `ANTHROPIC_API_KEY` in the Box
environment. Another OpenCode version fails with `Unsupported` once its service
answers, or with `Execution` when it lacks the `opencode service` commands. Rust
`agent.id()` returns the `ses_…`
session ID that `agents.get` accepts, including from another process.

```text
agents.create("opencode") ──exec───► check OpenCode's service registration; set the
                                     service address to 0.0.0.0:47096 when different;
                                     read the service password
                          ──tunnel─► GET /api/info                  (exactly 2.2.2)
                          ──exec───► opencode service start         (only when none runs)
                          ──tunnel─► POST /api/session              → Agent (ses_…)
agent.send(text)          ──tunnel─► POST …/prompt, delivery queue  → AgentTurn (msg_…)
turn.wait()               ──tunnel─► inbox, history, pending requests
agent.events()            ──tunnel─► GET /api/event, live only
```

Python opens events before submitting work, so the live stream can receive the
turn's first event:

```python
agent = await box.agents.create("opencode")
events = agent.events()
await events.opened()
turn = await agent.send("Summarize this project")
result = await turn.wait()
await events.aclose()
```

Cancelling a Python event read preserves the pending event for the next read.
Close the stream to release it without stopping the agent or the turn. OpenCode
does not support turn event streams and rejects non-null `data` on send.

In Node.js, `agent.events()` also exposes `opened()` and `return()`. Use
`read({ signal })` to cancel one pending read without losing its event; the next
read receives it. Plain `next()` has no per-read cancellation.

| Operation | Behavior |
|---|---|
| `agents.create` | Starts OpenCode's managed service on first use and creates a session. Only `cwd` and `config.model` (`provider/model`) are accepted |
| `agents.get` | Reads a session by its `ses_…` ID, starting the service again after a Box restart |
| `agent.send` | Switches the session's [model or effort](#models-and-effort) first when asked. Admits the text with `queue` delivery under a BoxLite-chosen `msg_…` ID. A lost response is retried once with that ID; a second failure is a `Network` error naming the ID to read with `get_turn` |
| `agent.get_turn`, `turn.state` | `get_turn` reads the turn now, among the newest 1,000 messages of the session (older turns, and IDs of messages that are not inputs, are `NotFound`); `turn.state` returns the snapshot taken when the handle was obtained. A turn is `queued` in the inbox; `running` or `waiting_input` until its run records an outcome; `completed`, `failed` or `cancelled` from that outcome; `unknown` when its execution was cut off and a later run took the next input. A [declined tool call](#declined-tool-calls) also reads `cancelled` |
| `turn.wait` | Polls every 500 ms. A timeout, an `unknown` turn, or a completed, cancelled or failed turn without a recorded result returns `InvalidState`; it never interrupts |
| `agent.get_state` | Reads the session's state now. `queued_turn_ids` are the inputs still in the inbox. `active_turn_id` is the oldest input still running since the last idle marker, so a steered input leaves the turn it joined active. `requests` are the questions and permissions that block any input still running, each under its own `turn_id`. Status is `busy` with an active or queued turn, else `ready`; `cursor` is `None`. It reads at most the newest 1,000 messages and changes nothing. A run with no idle marker and no input in that window reads `ready`. A read that must look up more than 1,000 subagent sessions, parents included, fails with `ResourceExhausted`, as it does for `agent.get_turn`. `agent.state` stays unsupported |
| `agent.items` | Reads the session's messages newest first; see [conversation reads](#conversation-reads). An item's `turn_id` is the nearest earlier input, or `None` when that lies more than 1,000 messages back. IDs are the message ID for inputs and start with it for the parts of a step, because providers reuse tool call IDs. `edit` and `patch` calls report `changes`; a `write` call has only its `input`. A `shell` call is `failed` when its command exits with another code than 0, is killed or times out |
| `agents.list` | Lists root sessions, starting the service when none runs |
| `agent.events` | Live events of the session and of subagent sessions created while the stream is open; `cursor` is `None` and `after` is rejected. Events of the session itself that name an input in OpenCode's `inboxID` carry it as `turn_id`; subagent events have none. Opening the stream fails with `Network` after 30 s without a response. The stream ends with one error, after any events that arrived before it: `Network` when the native stream ends or fails, `Internal` for an event that is not UTF-8 JSON or a subagent session ID that OpenCode would not mint, `ResourceExhausted` for an event over 1 MiB or a 1,001st subagent session |
| `agent.close` | Deletes the OpenCode session, its child sessions, and their history |
| `turn.steer` | Submits an input to the session. The receipt confirms admission only |
| `turn.interrupt` | Cancels a `queued` turn, which then reads as `NotFound`, and stops a `running` or `waiting_input` one. It succeeds without effect for a turn that ended or reads `unknown`. See [session scope](#session-scope) for a turn that ends or starts meanwhile |
| `agent.respond` | Replies to a pending question or permission request. Permission approval applies once. It looks for the request's turn among the newest 1,000 messages, and fails with `Network` before replying when that takes over 60 s |
| `agent.models` | The enabled models of the session's provider, or of every provider while the session has no model. `reasoning_levels` are OpenCode's variants after `default` |
| `agent.config`, `agent.capabilities` | The session's model, and its variant as `reasoning`; the operations above, with unknown limits as `None` |

BoxLite runs OpenCode's own managed service, the `opencode serve --service`
process that `opencode service start` launches, so OpenCode's recovery applies:

- **Address and password.** The service listens on `0.0.0.0:47096` so the Box
  tunnel reaches it. OpenCode keeps that address and the service password in its
  service configuration (mode 0600) under the Box user's home. Processes in the Box
  running as the same user, including the agent's own tools, can read the password.
- **Home directory.** If `HOME` is empty or unset, BoxLite uses the running user's
  home from `/etc/passwd` for the OpenCode service. An explicit `XDG_STATE_HOME`
  still selects the state directory. When neither a home nor a state directory
  is configured, Agent creation returns `InvalidState`. Set `HOME` to a directory
  writable by the Box user when creating the Box.
- **Refusals.** `agents.create` and `agents.get` return `InvalidState` when OpenCode
  remote access is on, when a service started outside BoxLite runs at another
  address, when the service at port 47096 does not answer, or when another server
  holds that port. BoxLite never stops or signals a process.
- **Stale registrations.** OpenCode's service registration outlives an unclean
  exit, and its pid can later belong to another process, which `opencode service set`
  would signal. BoxLite deletes a registration whose pid no longer runs
  `opencode serve --service` before it changes any setting.
- **Recovery.** After a Box restart, the next `agents.get` starts the service again.
  It resumes an interrupted turn, then delivers queued inputs, at least once: a
  tool call may run twice. Background shells end cancelled. A clone of a Box with a
  turn in flight resumes its own copy of that turn.

#### Declined tool calls

Declining a permission ends the turn, and the turn reads `cancelled`. OpenCode
2.2.2 records no outcome for it, so BoxLite recognizes the declined step in the
history on every read.

- **After a Box restart,** OpenCode 2.2.2 may resume the declined turn. It then
  reads `running` until it ends. [OpenCode 2.5.0](https://github.com/anomalyco/opencode/pull/68079)
  no longer resumes it, but BoxLite does not support that version yet.
- **In a subagent,** a declined call ends the subagent. OpenCode 2.2.2 may not tell
  the turn that started it, which can then stay `running` until you interrupt it.

#### Session scope

Sessions deny reading `.env` and `.env.*` files (`.env.example` stays readable).
A turn waiting on a question or permission lists it in its snapshot. A subagent's
request belongs to its creating turn or a later turn waiting on a follow-up.

OpenCode steers and interrupts a session, not a turn. Steering may reach a newer
turn that has started. Interrupting checks the turn first, so that newer work goes on:

```mermaid
sequenceDiagram
    participant C as Caller
    participant B as BoxLite
    participant O as OpenCode
    C->>B: interrupt(T)
    B->>O: read the queue
    opt T is queued
        Note over O: T may start here
        B->>O: cancel T
        B->>O: read the newest messages
        B-->>C: success if T is not among them
    end
    B->>O: read the history
    alt T ended or reads unknown
        B-->>C: success, nothing stopped
    else T runs or waits for input
        Note over O: T may end and T2 start here
        B->>O: interrupt the session
        Note over O: then T2 stops instead
        B-->>C: success
    end
```

- **A turn older than the newest 1,000 messages** is `NotFound` through the hosted
  API and the CLI, which read the turn first. A turn handle on a local Box stops it
  unless the session has been idle within those messages.
- **A reply without a message** can start when a cancel lands just as another turn
  ends, as [OpenCode users reported](https://github.com/anomalyco/opencode/issues/75004).

For a question with one string field, pass the answer as text. For other forms,
pass an object keyed by the native field keys in the answer's `data`. A pending
question holds the session until answered or interrupted. Create a new agent
to test questions if the existing session was created with a question deny rule.
Control operations reject explicit idempotency keys.

Run [`agent_opencode.rs`](../../src/boxlite/examples/agent_opencode.rs) for a
complete example.

### Record migration (breaking change)

Agent records from v0.11.0 represent values an adapter cannot know:

| Field | v0.11.0 | Now |
|---|---|---|
| `AgentState.cursor`, `AgentTurnState.cursor`, `AgentEvent.cursor` | Required string | Optional; missing when the adapter cannot resume after it: `None` in Rust and Python, absent in TypeScript, `null` in C JSON, empty in Go |
| `AgentCapabilities` queue, steering and retention limits | Required numbers | Optional; missing means unknown or unsupported, never zero (Go: `nil`) |

No operation returned these records before, so only code that reads or builds these fields changes.

### Namespace ownership

Accessing a Box's agent namespace does not start or resume the Box. Python's
`SimpleBox`, `SyncBox` and `SyncSimpleBox` accessors need no runtime initialization.
Node's native `JsBox.agents` and `SimpleBox.agents` both expose `Agents`.

In C, `boxlite_box_agents` requires a live `CBoxHandle` and a writable output
pointer. It returns `Ok` with an owned `CAgents` namespace without starting an
agent. Release that namespace with
`boxlite_agents_free`; release the Box separately with `boxlite_box_free`.
A null Box handle or output pointer returns `InvalidArgument`.

### Grouped options

In SDK calls, keep identifiers and message text positional; group optional arguments in these types:

| Options type | Used by | Fields |
|---|---|---|
| `AgentCreateOptions` | `agents.create` | working directory, config, retry key |
| `AgentSendOptions` | `agent.send` | queue/reject mode, JSON data, retry key, model, reasoning |
| `AgentControlOptions` | close, respond, steer, interrupt | retry key |
| `AgentWaitOptions` | `turn.wait` | timeout |
| `AgentEventsOptions` | both `events` methods | cursor |

Rust/Go accept option structs; Python accepts dataclass instances; Node accepts typed
objects. Python/Node may omit the options argument. Rust/Go use default/zero-valued
option structs. C uses corresponding `CAgent…Options` pointers; null means omitted.

### Inputs and records

Rust types live in `boxlite::agents`; Python types in `boxlite.agents`;
TypeScript types are exported from the package; Go types use the `Agent` prefix.

- Create selects an agent implementation and accepts a working directory, initial configuration and retry key.
- Send accepts text, optional JSON data, a retry key, `queue` (default) or `reject` mode, and a [model and effort](#models-and-effort).
- Close, respond, steer and interrupt accept a retry key. Wait accepts an optional timeout.
- Config includes model, reasoning, instructions, tools/MCP references, permissions, limits and output schema.
- Requests retain their originating turn and distinguish a question from a permission request. Responses distinguish an answer from explicit permission approval/denial.
- Agent/turn snapshots include an optional opaque cursor, requests and steering receipts; the cursor is absent when the adapter cannot resume events after it. Capability limits are optional: absent means unknown or unsupported, never zero. Results retain the turn ID, status, outcome, output, artifacts, usage and errors.
- Unknown execution and steering states are representable. Accepted and applied steering are distinct; a question outcome is distinct from a final answer.

These records define SDK data types. The
[REST design](../contributing/investigations/2026-10-28-agent-rest-api-design.md)
describes the first nine HTTP operations, including snapshot reads, resumable events,
steering and typed replies. It also defines cached getter behavior and retry
headers. The Rust REST client forwards create, snapshot, turn, and control calls
to an existing server. Response config accepts additional fields and validates
known types; request config rejects unknown fields. Close and interrupt require
HTTP 204. The remote `requests()` method is unsupported. The Rust client opens agent and turn SSE streams before returning, ignores
comment heartbeats, validates parent IDs, and bounds event size and buffering.
On an OpenCode agent subscription, a subagent event carries the subscribed
agent's ID in the outer `agent_id` field. Its native payload identifies the
child session, and its outer `turn_id` is null.
After 30 seconds without stream data (two heartbeat intervals), the client reports
a network error and closes the subscription. Dropping the stream releases the
connection without cancelling the turn. Agent writes return redirects as errors
and make one attempt. A turn result is valid for `wait()` only when its status
matches a `completed`, `failed`, or `cancelled` turn snapshot. An `unknown`
turn returns `InvalidState` even when the server includes a result.
The Runner serves all thirteen Agent routes. See the
[Runner request examples](../../apps/runner/README.md#agent-turns-and-event-streams).
Standalone `boxlite serve` omits Agent route registration.

### Node agent JSON numbers

Node agent calls, getters and event reads report a conversion error when a
returned JSON number exceeds the native binding's supported numeric range.
This includes nonzero numbers that would become zero, even inside arrays or
objects. Other finite fractions use JavaScript number precision. If an event
cannot be converted, subsequent reads report the same error.

### Go JSON mapping

Go's agent converters read the core's snake_case JSON fields. With `State()`
and `Events()`, nullable strings become empty strings. A null turn result
becomes nil, and a zero capability limit remains a pointer to zero.

Runner preserves field presence according to the Agent wire contract:

| Field | Omitted or null | Explicit value |
| --- | --- | --- |
| Creation config `model`, `reasoning`, `instructions` | Use the adapter default | Forward the string, including `""`. OpenCode rejects explicit instructions. |
| Creation option `cwd` | Omission uses the default. JSON null is invalid. | Forward the supplied directory, including an empty string. |
| Snapshot `cursor` and `active_turn_id` | Both keys are required. Each can be null. | Preserve each string independently, including `""`. |
| Send options `model`, `reasoning` | Omission keeps the current one. JSON null is invalid. | Forward the string. An empty string is invalid. |
| Event `data` | The key is required. JSON null is a valid payload. | Preserve the JSON value, including zero, false and nested nulls. |

Empty record arrays remain non-nil empty slices. Optional `json.RawMessage` data
normalizes absent or top-level null to nil; false, zero, empty collections and
nested nulls retain their JSON values.

Required event data and permission arguments preserve literal JSON null.
Answers and explicit permission responses
use different tagged records, so an answer cannot grant permission.

Retention is read from `idempotency_retention_seconds` using checked decimal
conversion to `time.Duration`, without a float64 intermediate. Sub-nanosecond
fractions are truncated; negative or out-of-range values return an error.

The core emits retention seconds as an exact decimal JSON number built from
integer seconds and nanoseconds, including Go's maximum duration
(`9223372036.854775807` seconds). Its JSON values retain integer and decimal
precision during parsing and serialization; Go keeps opaque payloads as
`json.RawMessage`. Values already constructed as floating-point numbers retain
that type's precision limits. Wait timeouts cross the C ABI as `double` seconds
and do not promise exact nanosecond representation for large durations.

The Go and C bindings preserve send and answer `data` as validated JSON,
including objects with a literal `$serde_json::private::Number` key.
Turn results and snapshots preserve any data the adapter returns. OpenCode
rejects non-null send data with `Unsupported`. Its terminal results and
snapshots of those results contain `data: null`, including after an answer.

Go calls and getters use the C SDK and these converters. One runtime drainer
dispatches asynchronous completions; getters copy their JSON synchronously.
Both event methods return a stream after the native subscription connects.

Agent namespaces are acquired lazily. Closing a Box releases its local Box handle;
an acquired namespace, agent or turn remains usable until `Runtime.Close`.
Agent wrappers must not be copied after first use. Garbage collection releases
local handles as a fallback, and `Runtime.Close` deterministically releases them.
`Agent.Close` invokes the core operation; it does not release the local handle.

Cancellation stops the Go wait, not submitted agent work. Late native handles
are released, including results already buffered when cancellation wins.
`Runtime.Close` wakes pending calls with `ErrRuntimeClosed` and rejects new calls.

### Go event streams

Go's `AgentEventsOptions.After` uses the empty string for a live subscription.
The hosted endpoint distinguishes an omitted cursor from an explicitly empty
one. The adapter determines whether a supplied cursor supports replay.

Open events before sending work: `agent.Events(ctx, AgentEventsOptions{})` waits
for native `on_open`. Opening errors return a nil stream. The opening context
also controls the subscription after connection.

`Next(ctx)` permits one reader; concurrent reads return `ErrInvalidState`.
Canceling that read returns its context error without consuming an event or
canceling the subscription. A stream retains at most 64 events and 4 MiB of
copied JSON. Oversized records are rejected before copying. Count or byte overflow
cancels the subscription with `ErrResourceExhausted`, preserving its accepted prefix.
Callbacks never wait for a reader, so a slow stream cannot block other calls.

An invalid event record is consumed once. `Next` returns a nil event and
an `*AgentEventDecodeError` identifiable with `errors.As`. Missing or mistyped
fields are named in the error without including the payload. All five outer
fields are required. Cursor and turn ID accept null, unfamiliar string kinds
are accepted, and `data` preserves any JSON value, including null. Call
`Next` again to read the following event, or close the stream.

A native end returns buffered events followed by sticky `io.EOF` or the native
error. Canceling the subscription context preserves buffered events, followed by
its context error. The first recorded error wins; completed native EOF is final.
`Close` discards unread events, wakes readers and requests native cancellation
without waiting. It preserves an earlier error and otherwise produces `io.EOF`.
Closing a stream does not interrupt agent work.

`Runtime.Close` discards buffers and makes reads return `ErrRuntimeClosed`, including when
the read context is also canceled at the read decision.
It cancels connected subscriptions before joining the ordinary drainer, then
dispatches only subscription callbacks until their terminals arrive. Other queued callbacks are discarded during teardown. Pending connects do not hold shutdown
open; their callback state is released after native runtime destruction.
Garbage collection requests stream closure as a fallback; deterministic cleanup
uses stream or runtime `Close`.

### Example: handle operation errors

Python (the Box may already exist; this call starts no work):

```python
from boxlite import AgentCreateOptions, UnsupportedError

try:
    agent = await box.agents.create(
        "coder", AgentCreateOptions(cwd="/workspace")
    )
except UnsupportedError as error:
    print(error)
```

Rust:

```rust,no_run
use boxlite::{BoxliteError, LiteBox};
use boxlite::agents::AgentCreateOptions;

async fn example(sandbox: &LiteBox) {
    let result = sandbox.agents()
        .create("coder", AgentCreateOptions::default()).await;
    assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
}
```

### C API and ownership

Include `boxlite.h`. `boxlite_box_agents` obtains `CAgents` from a live
`CBoxHandle`; release it with `boxlite_agents_free`. A null Box/output pointer
returns `InvalidArgument`.

| Purpose | C entry points |
|---|---|
| Agents | `boxlite_agents_create`, `boxlite_agents_get`, `boxlite_agents_list`, `boxlite_agent_close` |
| Work | `boxlite_agent_send`, `boxlite_agent_get_turn`, `boxlite_agent_turn_wait` |
| Events | `boxlite_agent_events`, `boxlite_agent_turn_events` |
| Interaction | `boxlite_agent_turn_steer`, `boxlite_agent_turn_interrupt`, `boxlite_agent_requests`, `boxlite_agent_respond` |
| Conversation reads | `boxlite_agent_get_state`, `boxlite_agent_items` |
| Models | `boxlite_agent_models` |
| Getters | `boxlite_agent_state/config/capabilities`, `boxlite_agent_turn_state` |

C option structs group the related arguments. `CAgentCreateOptions` contains
`cwd`, `config_json` and `idempotency_key`; `CAgentSendOptions` contains
`mode`, `data_json`, `idempotency_key`, `model` and `reasoning`. Control options contain
`idempotency_key`; event options contain `after`; wait options contain
`timeout_seconds`; page options contain `page_size` and `page_token`, where a
zero size selects the default. Null strings mean omitted. `AgentSendQueue = 0` and
`AgentSendReject = 1`.

Null options or a negative C timeout means no deadline.
Rust/Go use optional durations; Python uses `AgentWaitOptions.timeout` in seconds;
Node uses `AgentWaitOptions.timeoutSeconds`.

The C JSON fields use the following shapes. A question's
`schema` and an answer's `data` may be omitted. Nullable output fields use JSON
`null`; arrays remain arrays, including when empty.
The Rust core owns the shared mapping used by the CLI and C bindings,
so both surfaces use the same field names and validation rules.

| Record | C JSON fields |
|---|---|
| Config | Optional `model`, `reasoning`, `instructions`, `tools`, `mcp`, `permissions`, `limits`, `output_schema`; tools/MCP are string arrays |
| Request | `id`, `turn_id`, `kind`: either `{"type":"question","text":"…","schema":null}` or `{"type":"permission","tool":"…","arguments":{}}` |
| Response | `{"type":"answer","text":"yes"}` with optional `data`, or `{"type":"permission","approved":false}` |
| Steering receipt | `id`, `turn_id`, `status`: `accepted`, `applied`, `unused` or `unknown` |
| Agent snapshot | `id`, `status`, nullable `cursor`, nullable `active_turn_id`, `queued_turn_ids`, `requests`, `steering` |
| Turn snapshot | `id`, `agent_id`, `status`, nullable `cursor`, nullable `result`, `requests`, `steering` |
| Item page | `items`, `turns`, nullable `next_page_token`. A turn has `id`, `status`, nullable `text` and `error`. An item has `id`, nullable `turn_id` and `parent_id`, `type`, `status`, nullable `text`, `tool`, `plan` and `error`, and boolean `truncated` |
| Item tool | `name`, `kind`, nullable `title`, JSON `input`, nullable `output`, `changes`: records of `kind`, `path`, nullable `old_path` and `patch` |
| Models | `models`: records of `id`, `name` and `reasoning_levels`, a string array that is empty for a model without a choice |
| Agent page | `agents`: records of `id`, `agent` and nullable `title`; nullable `next_page_token` |
| Event | nullable `cursor`, `agent_id`, nullable `turn_id`, `kind` string, JSON `data` |
| Result | `turn_id`, `status`, nullable `outcome` (`answer` or `question`), nullable `text`, JSON `data`, `artifacts` string array, nullable JSON `usage`, nullable `error` string |
| Capabilities | `operations`, `input_kinds` string arrays; nullable integer `max_queued_turns`, `max_pending_steering`; nullable `idempotency_retention_seconds` number |

Agent status is `ready`, `busy`, `closing`, `closed` or `unknown`.
Turn status is `queued`, `running`, `waiting_input`, `interrupting`,
`completed`, `cancelled`, `failed` or `unknown`. Requests callbacks carry an
array of request records; wait/steer callbacks carry a result/receipt respectively.

A synchronous error means no callback will run. State/config/capability getters
clear `out_json` on error.

Send mode accepts `AgentSendQueue` or `AgentSendReject`; other values return
`InvalidArgument` synchronously without scheduling a callback.
Output/error pointers must be null or writable.

Errors written to `out_error` belong to the caller; release their messages with
`boxlite_error_free`. Callback error pointers and JSON strings are borrowed for
the callback's duration; copy their contents to retain them. JSON strings returned
through getter output pointers belong to the caller; use `boxlite_free_string`.

`boxlite_agent_free` and `boxlite_agent_turn_free` release local handles only;
they never close an agent or interrupt work. Null handles may be freed.

Event opening returns `Ok` when accepted; `on_open` receives the owned handle
only after the native stream connects, or a null handle and error on failure.
Open the agent stream before sending work when every live event is needed.

`boxlite_agent_events_free` signals cancellation without waiting for queue space.
Already queued events are delivered first, followed by exactly one terminal
`on_event` with null JSON; its error is null for cancellation or a natural end.
Keep `user_data` valid until the terminal callback returns, or until `on_open`
returns when opening fails.

While subscriptions are open, use one active `boxlite_runtime_drain` per runtime,
including callback execution, and do not recursively drain the same runtime.
Free subscriptions and drain their terminal callbacks before freeing the runtime;
runtime free discards queued callbacks. Do not free a runtime while a drain or
callback is active, or from its callback.

### CLI commands

The [CLI reference](cli/README.md#boxlite-agent) lists eleven flat `agent` commands.
BOX is positional. `create` and `ls` use `--agent IMPLEMENTATION`; other commands use
`--agent ID` to select an instance, with `--turn` and `--request` selecting its work.

`inspect` combines state and agent views, and `events` selects either scope.
SDKs expose `get`/`get_turn` methods; CLI targeting subsumes handle lookup.

`create` prints the new agent's ID, and every command prints JSON records in the
[C JSON shapes](#c-api-and-ownership).
CLI options reuse the five groups above and add `AgentInspectOptions` for view
selection.
