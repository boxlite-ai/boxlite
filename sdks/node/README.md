# BoxLite Node.js/TypeScript SDK

Embeddable VM runtime for secure, isolated code execution environments.

Access the [agent API](../../docs/reference/agents.md) through `JsBox.agents`
and `SimpleBox.agents` for agent and turn methods, grouped options and error handling.
On a local runtime, retain the stream with `const events = agent.events()` and
await `events.opened()` before sending work when the first live event matters.
Read from that same `events` stream, use `read({ signal })` to cancel one read,
and call `events.return()` to close it.

**Think "SQLite for sandboxing"** - a lightweight library embedded directly in your application without requiring a daemon or root privileges.

[![npm version](https://badge.fury.io/js/%40boxlite%2Fcore.svg)](https://badge.fury.io/js/boxlite)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)

**Upgrade notice:** existing local boxes with secrets must be recreated with explicit
`headers`, including boxes managed by `boxlite serve`. See the
[required-headers migration notes](../../docs/reference/configuration.md#secrets).

## Managed checkpoints

Pass a checkpoint to the ordinary create call to use it as the source for a new
box. The checkpoint handle manages checkpoint archives. Archive import loads
local `.boxlite` files. The CLI form for creating a box from a checkpoint is
`boxlite create --checkpoint ID [--name NAME]`.

In `CheckpointOptions`, `kind: "disk"` captures a stopped, idle source and is
the default. `kind: "full"` captures disk and memory from a running source.
Before requesting full capture, the SDK checks that the REST server advertises
`memory_checkpoints_enabled`.

The REST runtime's `checkpoints` handle exposes `create(source, name?, options?)`,
`list()`, `get(key)`, and `remove(key, force?)` as promises. Checkpoints survive
source deletion. `CheckpointInfo.kind` is `"disk"`, `"full"`, or `"unknown"` for
an unrecognized server kind. `CheckpointInfo.memorySizeBytes` is absent when
omitted by the server and preserves a reported zero.

```typescript
const checkpoint = await runtime.checkpoints.create("source", "dev-base");
const worker = await runtime.create({ checkpoint: checkpoint.id }, "worker");
```

A box created from a checkpoint inherits its saved execution settings. Setting any
other option, including `image` or `rootfsPath`, rejects with an invalid-argument
error before a request is sent.
This includes explicit defaults such as `detach: false` or
`advanced: { privileged: false }`, and empty lists such as `env: []`.
Cloud capture may initially report `creating`; query until `ready` before use.
`remove(key, true)` ignores absence only. Storage belongs to the server.
Local runtime checkpoint operations, including `create` with a checkpoint, reject
with an unsupported-operation error.

## Features

- **Hardware-level VM isolation** (KVM on Linux, Hypervisor.framework on macOS)
- **OCI container support** - Use any Docker/OCI image
- **Async-first API** - Built on native async Rust + napi-rs
- **Multiple specialized boxes**:
  - `SimpleBox` - Basic command execution
  - `CodeBox` - Python code sandbox
  - `BrowserBox` - Browser automation (Puppeteer/Playwright)
  - `ComputerBox` - Desktop automation (14 automation functions)
  - `InteractiveBox` - PTY terminal sessions
- **Zero daemon** - No background processes required
- **Cross-platform** - macOS ARM64, Linux x86_64/ARM64

## Installation

Usage reporting is on by default across backends. Set `BOXLITE_TELEMETRY=off`
before using BoxLite to disable it. See [what is sent and how to opt out](../../docs/concepts/telemetry.md).

```bash
npm install @boxlite-ai/boxlite
```

**Requirements:**
- Node.js 18 or later
- Platform with hardware virtualization:
  - macOS: Apple Silicon (macOS 12+)
  - Linux: x86_64 or ARM64 with KVM (`/dev/kvm` accessible)

**Not supported:** macOS Intel, Windows (use WSL2 with Linux requirements)

## Quick Start

### JavaScript

```javascript
import { SimpleBox } from '@boxlite-ai/boxlite';

async function main() {
  const box = new SimpleBox({ image: 'alpine:latest' });

  try {
    const result = await box.exec('echo', 'Hello from BoxLite!');
    console.log(result.stdout);  // Hello from BoxLite!
  } finally {
    await box.stop();
  }
}

main();
```

### TypeScript

```typescript
import { SimpleBox } from 'boxlite';

async function main() {
  const box = new SimpleBox({ image: 'alpine:latest' });

  try {
    const result = await box.exec('echo', 'Hello from BoxLite!');
    console.log(result.stdout);
  } finally {
    await box.stop();
  }
}

main();
```

### TypeScript 5.2+ (Async Disposal)

```typescript
import { SimpleBox } from 'boxlite';

async function main() {
  await using box = new SimpleBox({ image: 'alpine:latest' });
  const result = await box.exec('echo', 'Hello!');
  console.log(result.stdout);
  // Box automatically stopped when leaving scope
}

main();
```

## API Reference

### Runtime directory mounts

Directory mounts require a Linux x86_64 native Box.
Reopen an existing Box after its creator releases the runtime home, or connect through REST when `boxlite serve` owns that home; see [creating a native Box](../../docs/guides/native-vmm.md).

```typescript
import { JsBoxlite, type MountOptions } from "@boxlite-ai/boxlite";

const runtime = new JsBoxlite({}, "custom-kernel");
const box = await runtime.get("dev");
if (!box) throw new Error("Native Box 'dev' was not found");

const options: MountOptions = {
  source: "/srv/projects/demo",
  target: "/workspace",
  readOnly: true,
};
const mounted = await box.mount.add(options);
const current = await box.mount.get("/workspace"); // null when absent
const mounts = await box.mount.list();
await box.mount.remove("/workspace");
```

For a local managed volume, set `managedVolume` to its name or id instead of `source`:
`await box.mount.add({ managedVolume: "my-data", target: "/data" })`.
Exactly one source is required; the runtime rejects both or neither.
To mount one directory of a volume, add `subPath`, which must name an existing relative
directory without `..` or a symbolic link:
`await box.mount.add({ managedVolume: "my-data", subPath: "team/backend", target: "/work" })`.
`subPath` is refused without `managedVolume`.
Returned entries expose `source`, `target`, `readOnly`, `state`, `managedVolume`, and
`subPath`. A volume entry has an empty `source` and its canonical id in `managedVolume`;
`subPath` identifies the mounted subdirectory. Both nullable fields are
`null` when absent. A runtime addition mounts a volume at most once, whatever `subPath` it uses.

No mount operation starts the Box: `add` saves a stopped Box's mount for its next start as
`configured`, and returns `mounted` on a running Box after guest confirmation. `get` and
`list` include saved mounts. `remove` drops a saved declaration or lazily detaches a live
mount, preserving open descriptors, and fails with code `not_found` for an absent target.
The four states are described in the [CLI reference](../../docs/reference/cli/README.md#boxlite-mount).

`SimpleBox.mount` forwards to its existing Box and throws before that Box exists.
For REST on a Linux x86_64 server, source paths and managed volumes refer to that server's filesystem and local volume store.
Mount methods take no `AbortSignal`; abandoning a Promise only stops waiting, so inspect with
`get` or `list` before retrying.

### Remote BoxLite server (REST)

Connect to a remote BoxLite server instead of the local runtime.
Construct an `ApiKeyCredential` and pass it positionally:
`Boxlite.rest(url, credential)`.

```typescript
import { JsBoxlite, ApiKeyCredential } from '@boxlite-ai/boxlite';

const rt = JsBoxlite.rest(
  'http://localhost:8100',
  new ApiKeyCredential('your-api-key'),
);
const boxes = await rt.listInfo();

// Env discovery — returns null when BOXLITE_API_KEY is unset:
const cred = ApiKeyCredential.fromEnv();
const rt2 = JsBoxlite.rest('http://localhost:8100', cred ?? undefined);
```

`ApiKeyCredential` structurally satisfies the exported `Credential`
interface; functions can type their parameter as `Credential` and
accept any future credential kind without a signature change.

#### Routing prefix (vendor-agnostic)

Box-scoped requests resolve to `{url}/v1/{prefix}/…`. The
`v1` segment is hardcoded; `path_prefix` is an opaque, deployment-
defined routing value that the server tells the client to use via
`Principal.path_prefix` from `GET /v1/me`. The slot's semantics
are vendor-specific: boxlite cloud uses it for the organization
id; another deployment may use a workspace name, a region+team
pair, or any other multi-segment value such as `us-east/team-42`.

```typescript
import { JsBoxlite, BoxliteRestOptions, ApiKeyCredential } from '@boxlite-ai/boxlite';

const rt = JsBoxlite.rest(new BoxliteRestOptions({
  url: 'https://api.boxlite.ai',
  credential: new ApiKeyCredential('blk_live_…'),
  pathPrefix: 'acme',   // → requests hit /v1/acme/boxes
}));
```

When `pathPrefix` is unset, the client builds URLs without the
segment (`/v1/boxes/…`) — the canonical shape for single-tenant
deployments such as the local `boxlite serve` reference server.

The runtime pools its own connections to the server. Code that calls the REST API
with its own HTTP client instead should pool HTTP/2 sessions rather than open a
connection per request; see [Client transport](../../docs/reference/README.md#client-transport).

The CLI captures `Principal.path_prefix` at login and caches it
under the active profile, so subsequent `boxlite` commands route
correctly without an extra flag.

### Organization secrets

Use `rt.secrets` on an authenticated hosted runtime over HTTPS.
The credential selects the organization independently of `pathPrefix`.
Creating and removing secrets require `write:secrets`. Listing requires `read:secrets`.

```typescript
const saved = await rt.secrets.create({
  name: 'bot',
  value: process.env.BOT_TOKEN!,
  hosts: ['api.example.com'],
  headers: { Authorization: 'Bearer {value}' },
});
const policies = await rt.secrets.list();
const options = { image: 'alpine:latest', secrets: [{ secret: saved.name }] };
```

Pass `options` to `rt.create()` to bind by name. Names such as `api-key` and `API_KEY` select the same secret.
Supply bare hostnames or single-level wildcards such as `*.example.org`. With networking enabled, binding grants HTTPS access on port 443 even outside `allowNet`.
The proxy replaces a configured header only when the guest sends it. Choose trusted hosts because a server can echo injected headers back to the guest.

Create returns a `SecretIdentity` with the name and ID. List collects every page of `SecretMetadata` with hosts, header templates and placeholders.
Neither result contains the secret value.

Use `error.code` or `errorCode(error)` for runtime failures. Invalid input returns `invalid_argument`, a duplicate name returns `already_exists`, and denied access returns `config_error`.
If the create response is lost, check metadata before retrying. Listing needs read permission and cannot verify the value.

Call `await rt.secrets.remove(saved.id)` after destroying every Box that references the secret. Stopped Boxes retain their references.
On `invalid_state`, wait for destruction to finish, then retry with the same UUID.
See [organization secrets](../../docs/reference/configuration.md#organization-secrets) for address restrictions and recovery steps.

### Runtime Registry Options

```typescript
import { JsBoxlite } from 'boxlite';

const runtime = new JsBoxlite({
  imageRegistries: [
    {
      host: 'registry.example.com',
      auth: { username: 'user', password: 'password' },
    },
    {
      host: 'registry.local:5000',
      transport: 'http',
      search: true,
    },
  ],
});
```

### SimpleBox

Basic container for command execution.

```typescript
import { SimpleBox } from 'boxlite';

const box = new SimpleBox({
  image: 'python:slim',
  memoryMib: 512,    // Memory limit in MiB
  cpus: 2,           // Number of CPU cores
  name: 'my-box',    // Optional name
  autoRemove: true,  // Auto-remove on stop (default: true)
  workingDir: '/app',
  network: {
    outbound: {
      mode: 'enabled',
      allowNet: ['api.openai.com'],
      denyNet: ['api.openai.com:80'], // Denials win. Pass [] on update to clear.
    },
    inbound: {
      mode: 'disabled',
    },
  },
  // The pre-split shape `network: { mode, allowNet }` still works and
  // configures the outbound direction. Passing it together with `outbound`
  // is rejected.
  advanced: {
    vmm: 'libkrun', // BoxVmm: 'libkrun' (default) | 'native'
    capabilities: {
      add: ['NET_ADMIN'],
      drop: ['NET_RAW'],
    },
    networkRateLimit: { txKbps: 20_000, rxKbps: 200_000 },
  },
  env: { FOO: 'bar' },
  volumes: [
    // A host bind (local runtimes only)...
    { hostPath: '/tmp/data', guestPath: '/data', readOnly: false },
    // ...or a managed volume, by id or by name (REST runtimes).
    { managedVolume: 'my-data', guestPath: '/cache' },
    {
      managedVolume: 'vol_01K2EXAMPLE',
      guestPath: '/workspace',
      readOnly: true,
      subPath: 'team/backend',
    }
  ],
  ports: [
    { hostPort: 8080, guestPort: 80 }
  ],
  secrets: [
    {
      name: 'openai',
      value: process.env.OPENAI_API_KEY!,
      hosts: ['api.openai.com'],
      headers: { Authorization: 'Bearer {value}' },
    }
  ]
});

// Use `headers: { 'x-goog-api-key': '{value}' }` for a custom target.
// Use `headers: { Authorization: 'Bot {value}' }` for a custom format.
// headers is required; omitted, null and empty maps are rejected.

// Execute command
const result = await box.exec('ls', '-la', '/');
console.log(result.exitCode, result.stdout, result.stderr);

// Execute with options (cwd, user, timeout)
const pwdResult = await box.exec('pwd', [], undefined, {
  cwd: '/tmp',
  user: 'nobody',
  timeoutSecs: 30,
});
console.log(pwdResult.stdout); // "/tmp\n"

// Synchronous command execution with bounded output (non-interactive)
const syncResult = await box.exec('echo', ['hello'], undefined, {
  cwd: '/tmp',
  timeoutSecs: 10,
  sync: true,
  maxOutputBytes: 65536,
});
console.log(syncResult.exitCode, syncResult.stdout, syncResult.stdoutTruncated);

// Get box info
console.log(box.id);    // ULID
console.log(box.name);  // Optional name
const info = await box.info(); // Metadata
// null means unknown to this handle; [] means no active publications.
console.log(info.network?.publishedPorts);
// Local info reads do not query the live network backend; REST info performs a GET.
const refreshed = await runtime.getInfo(box.id);
console.log(refreshed?.network?.publishedPorts);

// Cleanup
await box.stop();
```

`info()`, `getInfo()`, and `listInfo()` expose `privileged` and `vmm`, the
guest mode and local VMM (`"libkrun"` or `"native"`) saved at creation. Local
metadata reports both values; REST runtimes reject `advanced.vmm` and report
`vmm` as `undefined` (and `privileged` as `undefined` when omitted by the server).

`advanced.networkRateLimit` takes `txKbps` (what the box sends) and `rxKbps`
(what reaches it) in kilobits per second, as non-negative safe integers. `0` or
an omitted direction leaves it unset: uncapped on a local runtime, the
organization's limit on a hosted server, which rejects a higher cap. Burst
allowances, packet-rate and connection limits are platform policy with no field
here. `info()`, `getInfo()`, and `listInfo()` expose the caps actually applied as
`networkRateLimit` (`undefined` when the box is uncapped or the server does not
report them).

### Guest SSH Control

`JsBox` and `SimpleBox` expose `box.ssh` to configure, observe, and disable
the guest SSH listener.

```typescript
import { readFile } from 'node:fs/promises';

const status = await box.ssh.configure({
  listenAddress: '0.0.0.0:2222',
  hostPrivateKey: await readFile('host_key', 'utf8'), // OpenSSH private key
  accounts: [
    {
      login: 'alice',
      authorizedKeys: [await readFile('alice.pub', 'utf8')],
      // Certificate auth instead of authorizedKeys:
      // ca: { publicKey: caPublicKey, principal: 'alice' },
    },
  ],
});
// { enabled: true, generation: 1n, listenAddress, hostPublicKey,
//   hostKeyFingerprint } — generation is a bigint (full u64).

await box.ssh.status();
await box.ssh.disable();
await box.ssh.enable(); // reuse saved configuration; requires a running box
```

See the [Node.js SSH reference](../../docs/reference/nodejs/README.md#guest-ssh-control)
for configuration types, return values, and errors.

### Runtime Image Management

`runtime.images` holds the images a runtime can boot from: the local cache on
an embedded runtime, the server's catalog on `JsBoxlite.rest(...)`. The same
code runs against either; `pull` is local only (a REST runtime pulls when a
box is created) and `usage`, `createAlias` and `deleteAlias` are REST only.

```typescript
import { JsBoxlite } from "boxlite";

const runtime = JsBoxlite.withDefaultConfig();

const images = await runtime.images.list();
for (const image of images) {
  console.log(image.repository, image.tag, image.id);
}

const detail = await runtime.images.get("docker.io/library/alpine");
console.log(detail.aliases, detail.versions.map((version) => version.digest));
await runtime.images.remove("docker.io/library/alpine");
```

`pull` fills a local cache ahead of time. A REST runtime refuses it as
unsupported, because creating a box there pulls the image:

```typescript
const pulled = await runtime.images.pull("alpine:latest");
console.log(pulled.reference, pulled.configDigest, pulled.layerCount);
```

See [the Node.js reference](../../docs/reference/nodejs/README.md#imagehandle)
for each method on each runtime.

### Private Registry Logins

On `JsBoxlite.rest(...)`, `runtime.images.registries` manages the logins the server
pulls private images with. The password goes up once and is never returned.
A local runtime throws `unsupported`: pass `imageRegistries` to its options
instead.

```typescript
const login = await runtime.images.registries.create({
  registryHost: "ghcr.io",
  repositoryPrefix: "acme/", // omit for the whole registry
  username: "acme-bot",
  password: process.env.GHCR_TOKEN!,
});
const box = await runtime.create({ image: "ghcr.io/acme/private-app:1" });
// ...
await runtime.images.registries.remove(login.id); // refused while a box pulls through it
```

See [the Node.js reference](../../docs/reference/nodejs/README.md#registryhandle).

### Live Execution Inventory

`await box.executions().list()` is available on native `JsBox` and `SimpleBox`.
It returns `ExecutionInfo[]` from the guest's live inventory, including the
main process: `executionId` (canonical guest ID), `argv`, `startedAt`
(Unix milliseconds), `tty`, and `isMainSession`. Completed processes disappear; this
is not execution history. Listing does not attach or consume output, and never
boots a stopped box. A stopped/unstarted native box returns an empty list; a
paused box returns an invalid-state error. An uncreated `SimpleBox` also
returns an empty list without creating its box.

Use `await box.executions().get(executionId)` for control-only access while
another client owns output, or `await box.executions().attach(executionId, false)`
to recover streams without stdin. Both are available on native `JsBox` and
`SimpleBox`, never start the box, and return a `JsExecution` supporting `kill()`,
`signal()`, and `wait()`. Only one output reader is permitted.

```typescript
for (const execution of await box.executions().list()) {
  console.log(execution.executionId, execution.argv, execution.isMainSession);
}
```

### CodeBox

Python code execution sandbox.

```typescript
import { CodeBox } from 'boxlite';

const codebox = new CodeBox({
  image: 'python:slim',  // default
  memoryMib: 512,
  cpus: 1
});

try {
  // Run Python code
  const result = await codebox.run(`
import math
print(f"Pi is approximately {math.pi}")
  `);
  console.log(result);  // Pi is approximately 3.141592653589793

  // Install packages
  await codebox.installPackage('requests');
  await codebox.installPackages('numpy', 'pandas');

  // Use installed packages
  const result2 = await codebox.run(`
import requests
response = requests.get('https://api.github.com/zen')
print(response.text)
  `);
  console.log(result2);
} finally {
  await codebox.stop();
}
```

### BrowserBox

Browser automation with remote debugging.

```typescript
import { BrowserBox } from 'boxlite';

const browser = new BrowserBox({
  browser: 'chromium',  // 'chromium', 'firefox', or 'webkit'
  memoryMib: 2048,
  cpus: 2
});

try {
  await browser.start();

  // Get CDP endpoint
  const endpoint = browser.endpoint();
  console.log(endpoint);  // http://localhost:9222

  // Connect with Puppeteer
  import puppeteer from 'puppeteer-core';
  const browserInstance = await puppeteer.connect({ browserURL: endpoint });

  const page = await browserInstance.newPage();
  await page.goto('https://example.com');
  const title = await page.title();
  console.log(title);

  await page.close();
} finally {
  await browser.stop();
}
```

### ComputerBox

Desktop automation with web access.

```typescript
import { ComputerBox } from 'boxlite';

const desktop = new ComputerBox({
  cpus: 2,
  memoryMib: 2048,
  guiHttpPort: 3000,   // default
  guiHttpsPort: 3001   // default (self-signed cert)
});

try {
  // Wait for desktop to be ready
  await desktop.waitUntilReady(60);

  // Mouse automation
  await desktop.mouseMove(100, 200);
  await desktop.leftClick();
  await desktop.doubleClick();
  await desktop.rightClick();
  await desktop.leftClickDrag(100, 100, 200, 200);

  const [x, y] = await desktop.cursorPosition();
  console.log(`Cursor at: ${x}, ${y}`);

  // Keyboard automation
  await desktop.type('Hello, World!');
  await desktop.key('Return');
  await desktop.key('ctrl+c');

  // Screenshot
  const screenshot = await desktop.screenshot();
  console.log(`${screenshot.width}x${screenshot.height} ${screenshot.format}`);
  // screenshot.data contains base64-encoded PNG

  // Scroll
  await desktop.scroll(500, 300, 'down', 5);

  // Get screen size
  const [width, height] = await desktop.getScreenSize();
  console.log(`Screen: ${width}x${height}`);

  // Access desktop via browser:
  // HTTP:  http://localhost:3000
  // HTTPS: https://localhost:3001 (self-signed certificate)
} finally {
  await desktop.stop();
}
```

### InteractiveBox

Interactive terminal sessions with PTY.

```typescript
import { InteractiveBox } from 'boxlite';

const box = new InteractiveBox({
  image: 'alpine:latest',
  shell: '/bin/sh',
  tty: true,  // Auto-detected if undefined
  memoryMib: 512,
  cpus: 1
});

try {
  await box.start();
  await box.wait();  // Blocks until shell exits
} finally {
  await box.stop();
}
```

## Examples

See [../../examples/node/](../../examples/node/) directory for complete examples:

```bash
# If installed via npm
npm install @boxlite-ai/boxlite
node simplebox.js

# If working from source
cd ../../sdks/node
npm install && npm run build
npm link
cd ../../examples/node
npm link @boxlite-ai/boxlite
node simplebox.js
```

## Error Handling

```typescript
import { SimpleBox, ExecError, TimeoutError, ParseError } from 'boxlite';

try {
  const box = new SimpleBox({ image: 'alpine:latest' });
  await box.exec('false');  // Exit code 1
} catch (err) {
  if (err instanceof ExecError) {
    console.error(`Command failed: ${err.command}`);
    console.error(`Exit code: ${err.exitCode}`);
    console.error(`Stderr: ${err.stderr}`);
  }
}
```

A failure the runtime itself reports carries a code that `errorCode(err)`
returns, such as `not_found` or `invalid_state`; it is `undefined` for any
other error. See [the Node.js reference](../../docs/reference/nodejs/README.md#errorcodeerr).

## Building from Source

Use Node.js 22 or later for development tooling, as installed by
`make setup:build`. The built SDK supports Node.js 18 or later.

```bash
# Clone repository
git clone https://github.com/boxlite-ai/boxlite.git
cd boxlite

# Install build tools and initialize submodules
make setup:build

# Build the native bindings and TypeScript, and link examples
make dev:node

# Check the SDK
make lint:node fmt:check:node test:unit:node

# Run an example
cd examples/node
node simplebox.js
```

### Maintaining the native bindings

Rust sources in `sdks/node/src/` use the workspace formatter. From the
repository root, run `make fmt:rust` before committing binding changes and
`make fmt:check:rust` to reproduce the CI formatting check.

The Rust bindings require `napi` 3.16.1+, `napi-derive` 3.7.0+, and
`napi-build` 2.6.0+. Update the runtime and macro generator together:
`napi-derive` selects `napi-derive-backend`, whose generated reference
conversions call the runtime's class identity and native borrow checks.
The npm `@napi-rs/cli` builds and packages the addon; its version does not
select the Rust macro backend.

Keep the `napi8` feature for Node.js 18 compatibility, and commit the Cargo
lockfile with dependency changes. After rebuilding, run `make test:unit:node`
and `make test:integration:node` on a VM-capable host to exercise native
class conversion and asynchronous calls. TypeScript checks alone do not
exercise the generated Rust bindings. Assess CodeQL findings with a fresh
scan; a successful build or a dismissed alert does not prove a finding is fixed.

## TypeScript Support

Full TypeScript support included:

```typescript
import {
  SimpleBox, CodeBox, BrowserBox, ComputerBox, InteractiveBox,
  type SimpleBoxOptions,
  type CodeBoxOptions,
  type BrowserBoxOptions,
  type ComputerBoxOptions,
  type InteractiveBoxOptions,
  type Secret,
  type ExecOptions,
  type ExecResult,
  type SyncExecResult,
  type Screenshot,
  type BrowserType
} from 'boxlite';
```

## Platform Requirements

### macOS
- Apple Silicon (ARM64)
- macOS 12+ (Monterey or later)
- Hypervisor.framework (built-in)

### Linux
- x86_64 or ARM64
- KVM enabled (`/dev/kvm` accessible)
- User in `kvm` group:
  ```bash
  sudo usermod -aG kvm $USER
  # Logout/login required
  ```

## Architecture

The SDK uses a dual-layer architecture:

1. **Layer 1 (Rust)**: napi-rs bindings to native BoxLite runtime
   - Direct mapping to Rust `boxlite` crate
   - Async operations via `env.spawn()` (non-blocking)
   - Stream handling via async iterators

2. **Layer 2 (TypeScript)**: Convenience wrappers
   - Specialized box classes (CodeBox, BrowserBox, etc.)
   - Error class hierarchy
   - Output collection helpers
   - TypeScript type definitions

## Performance

- Startup time: < 100ms
- Overhead vs Python SDK: < 5%
- Concurrent boxes: Limited by system resources
- Memory footprint: ~50-100MB per box (depends on image)

## Troubleshooting

**"BoxLite native extension not found"**
- Run `npm run build` to compile Rust bindings

**"Image not found"**
- BoxLite auto-pulls OCI images on first use
- Ensure internet connectivity

**"Permission denied" (Linux)**
- Check KVM access: `ls -l /dev/kvm`
- Add user to kvm group: `sudo usermod -aG kvm $USER`

**"Unsupported engine"**
- Only Apple Silicon Macs supported (not Intel)
- Windows users: Use WSL2 with Linux requirements

## Contributing

See [../../CONTRIBUTING.md](../../CONTRIBUTING.md) for development guidelines.

### Native binding tests

Checkpoint native REST tests run with
`make test:integration:node FILTER='checkpoint native'`. They use loopback HTTP
without a VM and are included in native binding coverage. Ordinary unit jobs
do not build the native module and exclude these integration tests.

From the repository root, run
`make test:integration:node FILTER='agent namespace'`. The native Box getter test
gets a Box from a loopback REST server and reads `box.agents`. It checks that
the result is a native `Agents` instance and the server received only the
initial Box lookup. The
[Rust REST client tests](../../src/boxlite/src/rest/litebox/tests/agents.rs)
cover the HTTP requests issued by `agents.create()` and `agents.get()`.
Separate Node tests reject plain-object and prototype-only method receivers
before the agent operation runs.

To compare Node and Python agent results with Rust in real OpenCode VMs, set
`BOXLITE_TEST_OPENCODE_BINARY` to the OpenCode 2.2.2 Linux binary and run
`make test:integration:agent-sdk-parity` from the repository root.

These receiver tests exercise napi-rs callback unwrapping. They do not exercise
the generated `FromNapiRef` and `FromNapiMutRef` conversions flagged by CodeQL,
so passing them does not establish that those pointer alerts are false positives.
The locked
[napi-rs backend 7.0.0](https://github.com/napi-rs/napi-rs/blob/f89400d99b136c5c8a27818654b91256832b5bd6/crates/backend/src/codegen/struct.rs#L168-L242)
checks `napi_unwrap`, validates the napi8 class tag, and registers a native borrow
before constructing either reference. The matching
[napi 3.16.1 runtime](https://github.com/napi-rs/napi-rs/blob/417375ad5ef1d8cb4c49edf13d2cc6c0204bb5b1/crates/napi/src/bindgen_runtime/native_borrow.rs#L688-L696)
rejects a null native pointer during borrow acquisition; its error propagates
before dereference. When reviewing an alert, compare its expanded conversion
path against these exact locked sources, including the guards between pointer
initialization and dereference.

## License

Apache 2.0 - See [../../LICENSE](../../LICENSE)

## Related Projects

- [Python SDK](../python/) - Python bindings (Python 3.10+)
- [C SDK](../c/) - C FFI bindings (early stage)
- [Core Runtime](../../boxlite/) - Rust runtime implementation

## Testing secret headers

From the repository root, run
`make test:integration:node FILTER='secret headers native boundary'`.
This builds the native addon and tests organization secret operations against
a loopback HTTP server. Missing, null, empty and malformed headers must fail
before Box creation. The suite requires the addon and runs without starting a VM.

`make coverage:node` measures TypeScript unit tests. Use
`make coverage:bindings:external` to measure the Rust binding through the
Node integration suite and the other SDKs.

## Support

- **Issues**: [GitHub Issues](https://github.com/boxlite-ai/boxlite/issues)
- **Documentation**: [docs/](../../docs/)
- **Examples**: [examples/](./examples/)

---

**Made with ❤️ by BoxLite Labs**

## Service tunnels

Use the built-in address from `node:net` to prepare a service tunnel:

```typescript
import { SocketAddress } from "node:net";

const tunnel = await box.network.tunnel(
  new SocketAddress({ address: "127.0.0.1", port: 3000 }),
  { isPublic: false },
);
```

Options default to public; private tunnels require a cloud runtime. IPv6 targets
use `new SocketAddress({ address: "::1", family: "ipv6", port: 3000 })`.
The target must have a nonzero port, a loopback or guest IP, and zero flowlabel.
Bare ports and the old `{ type: "tcp", ... }` target are rejected. Invalid argument
types can throw synchronously on the native network handle. TCP/Unix listener
shapes remain available for `tunnel.forward(listen)`.
See [private tunnels](../../docs/concepts/networking.md#private-cloud-tunnels).
