# Error codes and handling

## Hosted organization balance

BoxLite Cloud returns HTTP 403 with `code: insufficient_balance` and
`message: Insufficient balance. Top up your organization to continue.`
when a negative organization balance blocks an operation. Box API responses
carry `code` and `message` at the top level; Apps API responses nest them under
`error` with a `next` step. Read the code from the body. Handshake refusals
that a client may not be able to read, such as WebSocket and CONNECT, also
carry the code in the `X-BoxLite-Error-Code` header. Clients show the body's
`message` when they can read it and fall back to the default text above.
A request to a stopped App that would wake its Box receives the same 403 when
the balance refuses that start.
For Box, Volume or Checkpoint creation, Box start or recovery by a tenant,
command execution and Box file transfers, Cloud checks the authenticated request
organization before looking up the resource. A member of two organizations can
still use a funded organization's Boxes with that organization's credentials.
Requests in the funded organization for another organization's Box return 404.
Top up the organization and retry after the updated balance reaches Cloud.

The CLI prints the code and message. Rust returns `BoxliteError::InsufficientBalance`,
Python raises `InsufficientBalanceError`, Node exposes `errorCode(error) === "insufficient_balance"`,
C returns `InsufficientBalance`, and Go exposes `ErrInsufficientBalance` on `*boxlite.Error`.
An ordinary 403 continues to indicate insufficient permissions.

The Dashboard terminal shows the server's message when the balance refuses a
new session, or when an open session ends while the organization is blocked.

## Cloud request failures

Hosted Box API errors carry a `code`. Gateway timeouts can arrive without one.
Check the code before retrying a write. A `503 idempotency_outcome_unknown`
means the operation may have taken effect. Keep the original key and check the
resource before trying again. Some temporary `503` responses include `Retry-After`.
A Runner connection failure can return `502` without it. When the header is absent,
use client-side backoff and retry only if the operation is safe to repeat.

When start, resume, command execution or attach fails because the Box is in
the error state, the recorded cause determines the response.
With auto-resume disabled, attach still tries the assigned Runner because a
live session can survive a Box failure. If the Runner reports the Box missing,
attach returns the recorded Box failure. A missing execution still returns `404`.

| Recorded cause                                                                 | Status | `code`               | What to do                                        |
| ------------------------------------------------------------------------------ | ------ | -------------------- | ------------------------------------------------- |
| The platform job that moved the Box failed or timed out                        | 503    | `engine_unavailable` | Retry later; recover the Box if it stays in error |
| The image could not be pulled because it is missing or private without a login | 422    | `image_pull_failed`  | Fix the image reference or add a registry login   |
| The Box's own disk is full                                                     | 429    | `resource_exhausted` | Expand the disk or free space, then recover       |
| A value the runtime refused                                                    | 400    | `invalid_argument`   | Read the message; it names the input              |
| A state the caller must resolve first                                          | 409    | `invalid_state`      | Resolve the conflict, then retry                  |
| Anything else                                                                  | 500    | `internal`           | Report it with the `request_id`                   |

The recorded code takes priority over `recoverable`. A host disk failure returns
`503 engine_unavailable` even when `recoverable` is true. For failures without
a recorded code, an explained image pull failure is `image_pull_failed`, a
startup or stale-job timeout is `engine_unavailable`, a failure marked
recoverable is `resource_exhausted`, and anything else is `internal`.

When a `START_BOX` or `STOP_BOX` job ended in `error`, the control plane
reconciles the Box back to `started` if the assigned Runner reports a live VM
(except extended-outbound Boxes), and reconciles it back to `stopped` when the
failure was a control-plane timeout (leaving explicit Runner-reported failures,
create, delete, and checkpoint failures in `error`). When a Runner reports a
transient VM startup readiness timeout, `start` and auto-resume (`exec`,
`attach`, and preview) automatically retry starting the existing disk up to
twice within 15 minutes with a 15-second cooldown, unless the organization is
suspended or blocked on balance (`403`) or the Runner is draining or not ready
(`503 engine_unavailable`). On preview wake requests, a destroyed Box returns
`404 not_found` ahead of balance checks, and a blocked organization receives
`403 insufficient_balance` before any error-state retry or readiness refusal.

The API's answer, and the attach entry's refusal before the upgrade, also carry the
Box's `recoverable` flag and its `boxId`. Preview forwards these fields, `progress`
and `jobStatus` when supplied by the API. A failed deletion includes its job status
when known. A request refused because deletion is in progress returns
`409 invalid_state`. A lookup for a deleted Box returns `404 not_found`.

REST `get_or_create` creates a Box when the name lookup returns `404 not_found`.
Soft deletion releases the original name. If the lookup itself reports a failed
deletion (500 or 503), the SDK returns that failure without creating a Box.
An execution status probe returns `404 not_found` when the Runner has lost the
assigned Box and has no cached execution. The SDK stops reconnecting in that case.

Agent requests report image pull failures as `422` with `error.type` set to
`ImageError` and `error.code` set to `image_pull_failed`. For Runner HTTP errors
and rejected WebSocket upgrades, the API reads up to 64 KiB of error details.
Larger errors use the status fallback immediately. Successful streams are unaffected.

Other codes keep one meaning everywhere:

- `unauthenticated` (401) and `permission_denied` (403) are about credentials.
  `not_found` (404) is also the answer for a resource the caller may not see.
- `invalid_state` (409) also covers a change still in progress, an unsupported
  state, a Box that has not cleared admission, or an active attach on the same
  session. `already_exists` (409) is a name or key that is taken.
  Stopping a Box answers `409` when a change is still in progress, when the Box
  is not started, or when it failed on the way to another state; a failed Box is
  never moved to `stopped`, because that would restart its disk billing. A Box
  whose own stop failed keeps the recorded cause above (`503` for a timed-out
  stop) until the outcome is confirmed. Stopping an already stopped Box
  succeeds without another job or billing period. These `409` refusals precede
  every effect, so the same `Idempotency-Key` may be retried once the Box moved on.
- `timeout` (408 for a Box readiness wait, 504 for an upstream or attach deadline),
  `upstream_unavailable` (502 or 503), `database_error` (503)
  and `engine_unavailable` (503) mean a dependency of the platform did not
  answer in time, answered invalidly or is down. A connection failure with
  no identifiable source returns `503 upstream_unavailable`.
- `internal` (500) is a defect, and `config_error` (500) a wrong server setting.
- `invalid_argument` also covers malformed JSON (400) and bodies above the parser limit (413).
  Use POST for exec, signal and resize.
- `unsupported` means the parser cannot read the charset or content encoding
  (415), or the Runner lacks a capability such as synchronous execution or TTY
  resize (501). File transfers return `400 unsupported` when a container mount
  hides the requested path. Choose a path outside the mount.

HTTP refusals on a matched hosted Attach route before the upgrade use the same
`ErrorResponse` as HTTP proxy failures. For example, a missing execution returns HTTP 404 with
`{"error":"Not Found","message":"Execution not found","code":"not_found"}`.
Clients that cannot read the body can use `X-BoxLite-Error-Code`.
A reaped session is `410 session_reaped` and needs a new
session. A request or an upgraded connection that outlives a gateway limit is
answered `504` or closed by the gateway itself, so it carries no `code`.

## Error types

BoxLite uses a centralized error enum with specific variants for different error categories.

### `UnsupportedEngine`

Platform or hypervisor not supported.

**Cause:**
- Running on Windows
- Running on Intel Mac
- KVM not available on Linux
- Hypervisor.framework not available on macOS

**Example:**
```text
Error: unsupported engine kind
```

**Solution:**
- Use supported platform (macOS ARM64, Linux x86_64/ARM64)
- Verify hypervisor availability:
  - Linux: `grep -E 'vmx|svm' /proc/cpuinfo`
  - macOS: Ensure macOS 12+ on Apple Silicon

### `Engine(String)`

Hypervisor or VM engine error.

**Cause:**
- KVM module not loaded
- Insufficient permissions for `/dev/kvm`
- Hypervisor.framework error
- VM creation failed

**Example:**
```text
Error: engine reported an error: KVM is not available
```

**Solution:**
```bash
# Linux: Load KVM module
sudo modprobe kvm kvm_intel  # or kvm_amd

# Linux: Check /dev/kvm permissions
ls -l /dev/kvm

# Linux: Add user to kvm group
sudo usermod -aG kvm $USER
# (logout and login required)
```

### `Config(String)`

Invalid box configuration.

**Cause:**
- Invalid memory size (< 128 or > 65536)
- Invalid paths in volumes
- Invalid port numbers

**Solution:**
- Verify configuration parameters are within valid ranges
- Check file paths exist for volume mounts
- Ensure port numbers are valid (1-65535)

### `Storage(String)`

Filesystem or disk operation error.

**Cause:**
- Disk full (`~/.boxlite` partition)
- Permission denied writing to `~/.boxlite`
- Disk image creation failed
- QCOW2 operation failed
- A registry answered an image pull with an error. The message names the
  registry's OCI error code when it sent one: `MANIFEST_UNKNOWN` or
  `NAME_UNKNOWN` when it does not have the image, `DENIED` or `UNAUTHORIZED`
  when it will not serve it, as in
  `failed to pull manifest [MANIFEST_UNKNOWN]: ...`

**Example:**
```text
Error: storage error: No space left on device
```

**Solution:**
```bash
# Check disk space
df -h ~/.boxlite

# Check permissions
ls -ld ~/.boxlite
chmod 755 ~/.boxlite

# Clean up old boxes
boxlite rm <box>
```

### `Image(String)`

OCI image pull or extraction error.

**Cause:**
- Network connectivity issues
- Invalid image name or tag
- Registry authentication required
- Image not found in registry
- Corrupted image layers

**Example:**
```text
Error: images error: failed to pull image: 404 Not Found
```

**Solution:**
```bash
# Verify image exists
docker pull <image>

# Check network connectivity
ping registry-1.docker.io

# Authenticate for private images
docker login

# Clear the image cache if corrupted. Box disks are backed by files
# in it, so remove existing boxes first (boxlite rm).
rm -rf ~/.boxlite/images/*
```

### `Portal(String)`

Host-guest communication error (gRPC over vsock).

**Cause:**
- Guest agent not responding
- vsock connection failed
- gRPC timeout
- Guest initialization failed

**Example:**
```text
Error: portal error: connection timeout
```

**Solution:**
- Enable debug logging: `RUST_LOG=debug`
- Check if box is running: `box.info().await?.status`
- Restart box: `box.stop()` and recreate
- Report issue with logs if persists

### `Network(String)`

Network configuration or connectivity error.

**Cause:**
- gvproxy not running or crashed
- Port already in use
- Network backend initialization failed

**Example:**
```text
Error: network error: bind: address already in use
```

**Solution:**
```bash
# Check port availability
lsof -i :8080

# Stop conflicting process or use different port
ports=[(8081, 80, "tcp")]

# gvproxy runs inside each box's shim process; verify the shim is running
ps aux | grep boxlite-shim
```

### `Execution(String)`

Command execution error.

**Cause:**
- Command crashed or killed
- Execution timeout
- Streaming I/O error

For `exec`, a missing or non-executable command is *not* an `Execution` error:
the guest reports a finished execution, so `wait()` returns `exit_code == 127`
(not found) or `126` (found, not executable). The diagnostic arrives on stderr
without a TTY, or on merged stdout with a TTY. Rejection of the box's init
command during `start()` remains an `InvalidArgument` error; `boxlite run`
prints an error and exits `1`.

`exec` reports a startup refusal with the special codes `126` (the command
exists but is not executable) and `127` (the command was not found). Every
other exit code keeps its usual meaning; other startup failures, including an
unusable working directory, remain errors. See the
[CLI exit-code table](cli/README.md#exit-codes).

**Maintenance contract:** The guest classifier recognizes youki's init-error
marker and the fixed verdict suffix: `not found in $PATH` maps to `127`, and
`does not have correct permissions` maps to `126`. Match the suffix, never
substrings in the command name or path; those may contain either verdict.
The guest executor (`BOXLITE_EXECUTOR=guest`) classifies `Command::spawn`
directly: `NotFound` is `127` and `PermissionDenied` is `126`, with the same
wording. A configured working directory is judged first, so its failures
remain errors. Other startup failures remain errors.

**Example:**
```text
Error: Execution error: execution timed out after 30s
```

**Solution:**
- Check exit code and stderr:
  ```python
  result = await box.exec("command")
  if result.exit_code != 0:
      print(f"Failed: {result.stderr}")
  ```
- Treat `127` as "probe another tool" rather than a platform fault:
  ```python
  result = await box.exec("python3", "--version")
  if result.exit_code == 127:
      result = await box.exec("python", "--version")
  ```

### `Internal(String)`

Internal BoxLite error.

**Cause:**
- Unexpected internal state
- I/O error
- JSON parsing error
- Unhandled edge case

**Example:**
```text
Error: internal error: unexpected state transition
```

**Solution:**
- Enable debug logging: `RUST_LOG=debug python script.py`
- Report issue with full logs to GitHub
- Include BoxLite version, platform, and reproduction steps

### `NotFound(String)`

The named box, image, volume or snapshot does not exist.

**Cause:**
- Box ID doesn't exist, or the box was removed
- Image name not held: not in the local cache, or not in the server's catalog
- Volume or snapshot name doesn't exist

**Example:**
```text
Error: not found: 01JJNH8...
```

**Solution:**
- List what the runtime holds: `await runtime.list_info()` for boxes, `await runtime.images.list()` for images
- Verify the ID or name is correct
- Create the box, volume or snapshot, or use the image again, if needed

### `AlreadyExists(String)`

Box or resource already exists.

**Cause:**
- Duplicate box creation attempt
- Port already forwarded

**Example:**
```text
Error: already exists: box with this ID exists
```

**Solution:**
- Use existing box: `await runtime.get(box_id)`
- Remove existing box: `await runtime.remove(box_id)`
- Use different configuration (e.g., different port)

### `InvalidState(String)`

Box is in wrong state for requested operation.

**Cause:**
- Executing command on stopped box
- Stopping already stopped box
- Restarting box that never started

**Example:**
```text
Error: invalid state: cannot execute on stopped box
```

**Solution:**
- Check box status: `info = await box.info(); print(info.state.status)`
- Restart box if stopped: `await runtime.get(box_id)` (may auto-restart)
- Create new box if needed

### `InvalidArgument(String)`

CPU allocations outside the supported range or precision return this error.
For example, `cpus=0` returns `invalid argument: cpus must be finite and between 0.125 and 255`.
The engine also limits the guest vCPU count. See [CPU configuration](../guides/resource-limits.md#cpu-configuration).

The request itself is wrong; retrying it unchanged fails the same way. Over REST it is HTTP 400.

**Cause:**
- The box's main command (its `entrypoint`, else its `cmd`) is missing from the image or is not executable. `start()` reports this.
- An unknown Linux capability in the box's advanced options
- Box options that conflict, such as `detach=true` with remove-on-stop, or `ports` with networking disabled

**Example:**
```text
Error: invalid argument: executable 'httpd' not found in $PATH
```

**Solution:**
- Read the message: it names the input to fix.
- For a missing command, check which binaries the image ships, for example from a box with a shell: `await box.exec("which", "httpd")`. The name is looked up in the image's `PATH`, so use an absolute path for anything outside it.

## Error handling patterns

### Python

```python
import boxlite

async def safe_execution():
    try:
        async with boxlite.SimpleBox(image="python:slim") as box:
            result = await box.exec("python", "script.py")

            # Check exit code
            if result.exit_code != 0:
                print(f"Command failed: {result.stderr}")
                return

    except boxlite.NotFoundError:
        # One class per error type above, each with a `code` (`not_found`
        # here); see the Python reference's "Runtime failures" table.
        print("No such box or image")
    except boxlite.BoxliteError as e:
        print(f"Error [{getattr(e, 'code', '-')}]: {e}")

        # Enable debug logging for details
        # RUST_LOG=debug python script.py
```

### Node.js

```typescript
import { errorCode } from 'boxlite';

try {
  await runtime.remove('no-such-box');
} catch (err) {
  // The same codes as Python's `code`; see the Node.js reference's
  // `errorCode(err)` section.
  if (errorCode(err) === 'not_found') {
    console.log('No such box');
  } else {
    throw err;
  }
}
```

### Rust

```rust
use boxlite::{BoxOptions, BoxliteError, BoxliteResult, BoxliteRuntime, RootfsSpec};

#[tokio::main]
async fn main() -> BoxliteResult<()> {
    let runtime = BoxliteRuntime::default_runtime();
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        ..Default::default()
    };

    match runtime.create(options, None).await {
        Ok(_litebox) => {
            // Success
        }
        Err(BoxliteError::UnsupportedEngine) => {
            eprintln!("Platform not supported");
            return Err(BoxliteError::UnsupportedEngine);
        }
        Err(BoxliteError::Image(msg)) => {
            eprintln!("Image error: {}", msg);
            // Handle image-specific error
        }
        Err(e) => {
            eprintln!("Unexpected error: {}", e);
            return Err(e);
        }
    }

    Ok(())
}
```
