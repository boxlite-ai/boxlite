# BoxLite C SDK

C bindings for the BoxLite runtime, providing a stable C API for integrating BoxLite into C/C++ applications.

The [agent API](../../docs/reference/agents.md#c-api-and-ownership) covers
Box-owned sessions, turns, callbacks and handle ownership.
The CLI and C agent API share the core JSON mapping documented there. Open an
event stream before sending work, and drain the terminal callback after freeing
the subscription before releasing its `user_data` or the runtime.

**C Standard:** C11-compatible compiler (GCC/Clang)

**Upgrade notice:** existing local boxes with secrets must be recreated with explicit
`headers`, including boxes managed by `boxlite serve`. See the
[required-headers migration notes](../../docs/reference/configuration.md#secrets).

## Managed checkpoints

Execution setters are rejected even when they set defaults, such as
`boxlite_options_set_detach(opts, 0)`, before or after checkpoint selection.
Null, empty or invalid UTF-8 checkpoint input returns `InvalidArgument` from
create; it never falls back to the constructor's image. A synchronous refusal
leaves the options handle owned by the caller.

A checkpoint is a source for a new box, like an image: pass it to the ordinary
create call. The checkpoint handle only manages checkpoints. Archive import is a
separate operation for local `.boxlite` files and is unchanged. The CLI form is
`boxlite create --checkpoint ID [--name NAME]`.

`boxlite_checkpoint_create` captures a disk checkpoint from a stopped box.
`boxlite_checkpoint_create_with_options` accepts `NULL` or `"disk"` for the same
capture. Pass `"full"` to capture disk, guest memory, and VM state from a running
box. Full capture checks that the REST server advertises
`capabilities.memory_checkpoints_enabled` through `GET /v1/config` before
submitting the capture. Disk capture skips that request.

Checkpoint creation, listing, lookup, and removal require a REST runtime and
use its post-and-drain event queue. Local runtimes
deliver an unsupported-operation error through the same callback queue.
To create a Box from a checkpoint, call `boxlite_options_set_checkpoint` on the
options and pass them to `boxlite_create_box`. Only the name may accompany it.
Input strings are copied before return. Metadata callbacks own `CCheckpointInfo`
or `CCheckpointList`; release them with `boxlite_free_checkpoint_info` or
`boxlite_free_checkpoint_list`. List entries belong to the list. Error
pointers are borrowed during callback dispatch.

`CCheckpointInfo.kind` is `"disk"`, `"full"`, or `"unknown"` for an
unrecognized server kind. Read `memory_size_bytes` when
`has_memory_size_bytes` is 1, including when the reported size is zero.
When the flag is 0, the size is absent and the numeric field is zero.

Cloud capture may initially report `creating`; wait for `ready` before use.
A Box created from a checkpoint inherits all saved execution settings; any other
option fails the create with an invalid-argument error.
Force removal ignores absence and never bypasses active use.
Storage belongs to the server. Existing native archive
export/import remains available.
`boxlite_box_name` returns an owned name string, released with
`boxlite_free_string`, or null for an unnamed Box.

## Table of Contents

- [Overview](#overview)
- [Features](#features)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [API Overview](#api-overview)
  - [Simple API](#simple-api)
  - [Native API](#native-api)
    - [Network Tunnels](#network-tunnels)
  - [Error Handling](#error-handling)
- [Complete API Reference](#complete-api-reference)
- [Examples](#examples)
- [Memory Management](#memory-management)
- [Threading & Safety](#threading--safety)
- [Platform Support](#platform-support)
- [Migration Guide](#migration-guide)
- [Troubleshooting](#troubleshooting)
- [Architecture](#architecture)
- [Links](#links)

---

## Overview

The C SDK provides two API styles:

1. **Simple API** (`boxlite_simple_*`) - Convenience layer for common use cases
   - No runtime setup required
   - Auto-managed runtime
   - Buffered command results
   - Automatic cleanup

2. **Native API** (`boxlite_*`) - Full-featured, flexible interface
   - Typed `CBoxliteOptions` configuration
   - Streaming output callbacks
   - Fine-grained control
   - Advanced features (volumes, networking, etc.)

Both APIs support:

- ✅ Structured error handling (error codes + messages)
- ✅ OCI container images
- ✅ Hardware-accelerated VMs (KVM/Hypervisor.framework)
- ✅ Command execution with streaming output
- ✅ Box lifecycle management
- ✅ Performance metrics
- ✅ Multi-box management

---

## Features

Secrets for outbound HTTPS can use `boxlite_options_add_secret_with_headers()`.
Pass parallel header-name and template arrays, such as `"x-goog-api-key"` and
`"{value}"`. At least one entry is required; zero entries are rejected at creation. Templates must
contain exactly one `{value}`; empty strings are rejected at box creation.
The existing `boxlite_options_add_secret()` remains ABI-compatible, but its
headerless secret is rejected at creation. Use the plural function above.

### Organization secrets

Use an authenticated hosted REST runtime. `boxlite_runtime_secrets` returns a
handle for the credential's organization. Calls block until completion.
Create and remove require `write:secrets`. Listing requires `read:secrets`.

```c
// Borrow a REST runtime and a UTF-8 JSON string prepared by your JSON encoder.
BoxliteErrorCode save_secret(CBoxliteRuntime *runtime, const char *spec,
                             char **identity, CBoxliteError *error) {
  CBoxliteSecretHandle *store = NULL;
  *identity = NULL;
  BoxliteErrorCode code = boxlite_runtime_secrets(runtime, &store, error);
  if (code == Ok) {
    code = boxlite_secret_create(store, spec, identity, error);
    boxlite_free_secret_handle(store);
  }
  return code;
}
```

Encode `name`, `value`, a nonempty `hosts` array and a `headers` object such as
`{"Authorization":"Bearer {value}"}`. Omitting `placeholder` selects
`<BOXLITE_SECRET:{name}>`.

Use a bare hostname such as `api.example.org` or a single-level wildcard such
as `*.example.org`. Choose trusted services that keep injected headers private.
With outbound networking enabled, binding can grant HTTPS access on port 443
even when `allow_net` omits the host.

- Creation returns JSON with `id` and `name`. Pass the name to
  `boxlite_options_add_secret_reference(opts, name)` when creating a Box.
  Names such as `api-key` and `API_KEY`
  [normalize to the same key](../../docs/reference/configuration.md#organization-secrets).
  Creating the second returns `AlreadyExists`.
- `boxlite_secret_list(store, &json, &error)` collects all pages into an array
  of IDs, names, hosts, header templates and placeholders. Values stay private.
  If a create reply is lost, check the list before retrying. A matching name
  cannot confirm which value was saved.
- On success, the library allocates the JSON result. The caller owns it
  even after releasing the handle and must call `boxlite_free_string` once.
  On failure, the result pointer is null. Release the library's error
  message with `boxlite_error_free(&error)` before reusing the error struct.
- `boxlite_secret_remove(store, id, &error)` accepts the UUID. Destroy all
  referencing Boxes first, including stopped Boxes. If removal returns
  `InvalidState` while destruction is pending, wait and retry the same UUID.

### Organization outbound proxies

Use a Cloud runtime and a registered name. For a Box with outbound networking
enabled, copy the selection into the existing options before submitting create.

```c
BoxliteErrorCode code = boxlite_options_set_outbound_proxy(opts, "office", "proxy");
if (code == Ok) {
  code = boxlite_create_box(runtime, opts, on_create, data, &error);
}
if (code != Ok) {
  boxlite_options_free(opts);
}
```

Omitting the setter keeps ordinary creation. Passing two NULL arguments
explicitly requests an unbound Cloud Box. A checkpoint inherits its binding,
so omit the setter for checkpoint creation and for get-or-create.

After successful submission the library owns the options. A managed failure
reaches the normal callback with a null handle and a `proxy_create` JSON
message. Copy `admission`, `http_status` and `box_id` before returning.

An admitted Box may still be starting. Reconcile an unknown outcome before retrying.

Use `boxlite_network_update_outbound` with just `{"proxy":"office"}` to bind
or `{"proxy":null}` to unbind. A `proxy_binding` JSON error carries the state
and available HTTP status of an unconfirmed write. Send changes to rules and
UDP preferences separately.

Read `network->proxy_known` on the result of `boxlite_box_info` before
interpreting `outbound_proxy` and `outbound_udp`. These borrowed strings expire
with the info object. Use a matching library for these appended network fields.

Use `boxlite_outbound_proxy_read` with a name or NULL for the whole organization.
The create, update and delete functions return JSON receipts. Check the state,
retain the original `registration_id` for subsequent edits and deletion, and
free each returned JSON string once with `boxlite_free_string`.

### Core Features

- **C-compatible FFI bindings** (`cdylib`, `staticlib`)
- **Auto-generated header file** (`include/boxlite.h`)
- **Structured error handling** - Error codes + detailed messages
- **Simple convenience API** - Auto-cleanup
- **Streaming output support** - Real-time callbacks
- **Typed configuration** - Builder-style options and typed result structs

### Advanced Features

- **Box lifecycle management** - Create, start, stop, restart, remove
- **Persistent boxes** - Cross-process reattachment
- **Performance metrics** - Runtime and per-box statistics
- **Multiple boxes** - Concurrent container management
- **Prefix lookup** - Find boxes by ID prefix

---

## Installation

Usage reporting is on by default across backends. Set `BOXLITE_TELEMETRY=off`
before using BoxLite to disable it. See [what is sent and how to opt out](../../docs/concepts/telemetry.md).

### Prerequisites

**macOS:**

- Apple Silicon (ARM64) or Intel x86_64
- macOS 11.0+ (Big Sur or later)
- Xcode Command Line Tools

**Linux:**

- x86_64 or ARM64 architecture
- KVM support (check: `kvm-ok` or `lsmod | grep kvm`)
- GCC or Clang

### Building from Source

```bash
# From repository root
git clone https://github.com/boxlite/boxlite.git
cd boxlite

# Initialize submodules (REQUIRED!)
git submodule update --init --recursive

# Build C SDK
cargo build --release -p boxlite-c

# Outputs:
# - target/release/libboxlite.{dylib,so}     (shared library)
# - target/release/libboxlite.a              (static library)
# - sdks/c/include/boxlite.h                 (auto-generated header)
```

### Option 1: Direct Linking (Development)

```bash
# Copy library and header to your project
cp target/release/libboxlite.{dylib,so} /path/to/your/project/lib/
cp sdks/c/include/boxlite.h /path/to/your/project/include/

# Compile your program
gcc -I/path/to/include -L/path/to/lib -lboxlite your_program.c -o your_program

# macOS: Set runtime library path
install_name_tool -add_rpath /path/to/lib your_program

# Linux: Set LD_LIBRARY_PATH
export LD_LIBRARY_PATH=/path/to/lib:$LD_LIBRARY_PATH
./your_program
```

### Option 2: CMake (Recommended)

See `examples/c/CMakeLists.txt` for a complete example.

```cmake
cmake_minimum_required(VERSION 3.15)
project(my_boxlite_app C)

set(BOXLITE_ROOT "/path/to/boxlite")
set(BOXLITE_INCLUDE_DIR "${BOXLITE_ROOT}/sdks/c/include")
set(BOXLITE_LIB_DIR "${BOXLITE_ROOT}/target/release")

include_directories(${BOXLITE_INCLUDE_DIR})

add_executable(my_app main.c)
target_link_libraries(my_app ${BOXLITE_LIB_DIR}/libboxlite.dylib)

# Set RPATH
if(APPLE)
    set_target_properties(my_app PROPERTIES
        BUILD_RPATH "${BOXLITE_LIB_DIR}"
    )
endif()
```

---

## Quick Start

### Simple API (Recommended for Most Use Cases)

```c
#include <stdio.h>
#include "boxlite.h"

int main() {
    // Create a box with no runtime management
    CBoxliteSimple* box;
    CBoxliteError error = {0};

    if (boxlite_simple_new("python:slim", 0, 0, &box, &error) != Ok) {
        fprintf(stderr, "Error %d: %s\n", error.code, error.message);
        boxlite_error_free(&error);
        return 1;
    }

    // Run a command
    const char* args[] = {"-c", "print('Hello!')", NULL};
    CBoxliteExecResult* result;

    if (boxlite_simple_run(box, "python", args, 2, &result, &error) == Ok) {
        printf("Output: %s\n", result->stdout_text);
        printf("Exit code: %d\n", result->exit_code);
        boxlite_result_free(result);
    }

    // Cleanup (auto-stop and remove)
    boxlite_simple_free(box);
    return 0;
}
```

### Native API (For Advanced Use Cases)

```c
#include <stdio.h>
#include "boxlite.h"

void output_callback(const char* text, int is_stderr, void* user_data) {
    FILE* stream = is_stderr ? stderr : stdout;
    fprintf(stream, "%s", text);
}

int main() {
    CBoxliteRuntime* runtime = NULL;
    CBoxHandle* box = NULL;
    CBoxliteError error = {0};

    // Create runtime
    if (boxlite_runtime_new(NULL, NULL, 0, &runtime, &error) != Ok) {
        fprintf(stderr, "Error %d: %s\n", error.code, error.message);
        boxlite_error_free(&error);
        return 1;
    }

    // Create box with typed options
    CBoxliteOptions* opts = NULL;
    if (boxlite_options_new("alpine:3.19", &opts, &error) != Ok) {
        fprintf(stderr, "Error %d: %s\n", error.code, error.message);
        boxlite_error_free(&error);
        boxlite_runtime_free(runtime);
        return 1;
    }
    boxlite_options_set_network_enabled(opts);
    boxlite_options_set_network_inbound_disabled(opts);

    CAdvancedBoxOptions* advanced = NULL;
    if (boxlite_advanced_options_new(&advanced, &error) != Ok) {
        boxlite_options_free(opts);
        boxlite_runtime_free(runtime);
        return 1;
    }
    if (boxlite_advanced_options_set_vmm(advanced, "libkrun", &error) != Ok) {
        fprintf(stderr, "Error %d: %s\n", error.code, error.message);
        boxlite_error_free(&error);
        boxlite_advanced_options_free(advanced);
        boxlite_options_free(opts);
        boxlite_runtime_free(runtime);
        return 1;
    }
    const char* cap_add[] = {"NET_ADMIN"};
    const char* cap_drop[] = {"NET_RAW"};
    if (boxlite_advanced_options_set_capabilities_add(advanced, cap_add, 1) != Ok ||
        boxlite_advanced_options_set_capabilities_drop(advanced, cap_drop, 1) != Ok) {
        fprintf(stderr, "Invalid Linux capability list\n");
        boxlite_advanced_options_free(advanced);
        boxlite_options_free(opts);
        return 1;
    }
    boxlite_options_set_advanced(opts, advanced);
    boxlite_advanced_options_free(advanced);

    if (boxlite_create_box(runtime, opts, &box, &error) != Ok) {
        fprintf(stderr, "Error %d: %s\n", error.code, error.message);
        boxlite_error_free(&error);
        boxlite_options_free(opts);
        boxlite_runtime_free(runtime);
        return 1;
    }
    boxlite_options_free(opts);

    // Start command with streaming output, then wait for completion
    int exit_code = 0;
    const char* args[] = {"-la", "/"};
    BoxliteCommand cmd = {
        .command = "/bin/ls",
        .args = args,
        .argc = 2,
    };
    CExecutionHandle* execution = NULL;

    if (boxlite_execute(box, &cmd, output_callback, NULL, &execution, &error) == Ok) {
        if (boxlite_execution_wait(execution, &exit_code, &error) == Ok) {
            printf("\nExit code: %d\n", exit_code);
        }
        boxlite_execution_free(execution);
    }
    if (error.code != Ok) {
        fprintf(stderr, "Error: %s\n", error.message);
        boxlite_error_free(&error);
    }

    // Cleanup (runtime frees all boxes)
    boxlite_runtime_free(runtime);
    return 0;
}
```

### Runtime Image Management

`boxlite_runtime_images()` returns the images a runtime can boot from: the
local cache on a runtime from `boxlite_runtime_new()`, the server's catalog on
a REST runtime. Pull is local only (a REST runtime pulls when a box is
created) and usage is REST only. Each operation queues its work and calls back
from `boxlite_runtime_drain()`:

```c
static void on_list(CImageInfoList* list, CBoxliteError* error, void* done) {
    if (error->code == Ok) {
        printf("Images: %d\n", list->count);
        boxlite_free_image_info_list(list);
    }
    *(int*)done = 1;
}

static void on_removed(CBoxliteError* error, void* done) {
    if (error->code != Ok) {
        fprintf(stderr, "remove failed: %s\n", error->message);
    }
    *(int*)done = 1;
}

CBoxliteImageHandle* images = NULL;
if (boxlite_runtime_images(runtime, &images, &error) == Ok) {
    int listed = 0;
    if (boxlite_image_list(images, on_list, &listed, &error) == Ok) {
        while (!listed && boxlite_runtime_drain(runtime, -1, &error) >= 0) {
        }
    }

    // A name, not a reference: "docker.io/library/alpine:3.20" is refused.
    int removed = 0;
    if (boxlite_image_remove(images, "docker.io/library/alpine", on_removed,
                             &removed, &error) == Ok) {
        while (!removed && boxlite_runtime_drain(runtime, -1, &error) >= 0) {
        }
    }

    boxlite_image_free(images);
}
```

`boxlite_image_get()` and `boxlite_image_create_alias()` deliver a `CImageDetail`
(aliases, versions newest first, and alias history) and `boxlite_image_usage()` a
`CImageUsage`. See
[Images in the C reference](../../docs/reference/c/README.md#images) for each
operation on each runtime.

### Private Registry Logins

On a REST runtime, `boxlite_image_registries()` returns the logins the
server pulls private images with; a local runtime answers `Unsupported` and
takes its logins from `image_registries` instead. The password is copied,
sent once, and never returned.

```c
static void on_created(CRegistryCredential* login, CBoxliteError* error,
                       void* user_data) {
    if (error->code == Ok) {
        printf("added %s for %s/%s\n", login->id, login->registry_host,
               login->repository_prefix);
        boxlite_free_registry_credential(login);
    }
    *(int*)user_data = 1;
}

CBoxliteRegistryHandle* registries = NULL;
if (boxlite_image_registries(runtime, &registries, &error) == Ok) {
    int done = 0;
    if (boxlite_registry_create(registries, "ghcr.io", "acme/", "acme-bot",
                                getenv("GHCR_TOKEN"), on_created, &done,
                                &error) == Ok) {
        while (!done && boxlite_runtime_drain(runtime, -1, &error) >= 0) {
        }
    }
    boxlite_registry_free(registries);
}
```

See [Registries in the C reference](../../docs/reference/c/README.md#registries).

### Guest SSH Control

`boxlite_box_ssh_configure()`, `boxlite_box_ssh_status()`,
`boxlite_box_ssh_enable()`, and `boxlite_box_ssh_disable()` configure, query,
enable saved configuration, and disable guest SSH through
the Native API. See the [C SSH reference](../../docs/reference/c/README.md#guest-ssh-control)
for configuration fields, callbacks, and `CSshStatus`.

---

## API Overview

### Simple API

The Simple API provides a streamlined interface for common use cases with automatic resource management.

#### Key Functions

```c
// Create and auto-start a box
BoxliteErrorCode boxlite_simple_new(
    const char* image,          // "python:slim", "alpine:3.19", etc.
    double cpus,                // 0 = default; fractions require a Linux execution host
    int memory_mib,             // 0 = default (512)
    CBoxliteSimple** out_box,
    CBoxliteError* out_error
);

// Run command and get buffered result
BoxliteErrorCode boxlite_simple_run(
    CBoxliteSimple* box,
    const char* command,
    const char** args,          // NULL-terminated array
    int argc,
    CBoxliteExecResult** out_result,
    CBoxliteError* out_error
);

// Free result (stdout, stderr, exit code)
void boxlite_result_free(CBoxliteExecResult* result);

// Auto-cleanup (stop + remove)
void boxlite_simple_free(CBoxliteSimple* box);
```

#### When to Use Simple API

- ✅ Quick prototypes and scripts
- ✅ Single-box applications
- ✅ Buffered output is acceptable
- ✅ Standard resource limits (2 CPUs, 512 MB)

#### When to Use Native API Instead

- ❌ Need streaming output callbacks
- ❌ Custom volumes or networking
- ❌ Multi-box orchestration
- ❌ Advanced configuration (custom box options)

### Native API

The Native API provides full control and advanced features.

#### Runtime Management

```c
// Get version
const char* boxlite_version(void);

typedef enum BoxliteRegistryTransport {
    BoxliteRegistryTransportHttps = 0,
    BoxliteRegistryTransportHttp = 1,
} BoxliteRegistryTransport;

typedef struct BoxliteImageRegistry {
    const char* host;
    BoxliteRegistryTransport transport;
    int skip_verify;
    int search;
    const char* username;
    const char* password;
    const char* bearer_token;
} BoxliteImageRegistry;

// Create runtime with options
BoxliteErrorCode boxlite_runtime_new(
    const char* home_dir,            // NULL = ~/.boxlite
    const BoxliteImageRegistry* image_registries, // NULL = default registries
    int image_registries_count,
    CBoxliteRuntime** out_runtime,
    CBoxliteError* out_error
);

// Graceful shutdown
BoxliteErrorCode boxlite_runtime_shutdown(
    CBoxliteRuntime* runtime,
    int timeout,  // 0=default(10s), -1=infinite
    CBoxliteError* out_error
);

// Runtime-wide metrics
BoxliteErrorCode boxlite_runtime_metrics(
    CBoxliteRuntime* runtime,
    CRuntimeMetrics* out_metrics,
    CBoxliteError* out_error
);

// Free runtime (auto-frees all boxes)
void boxlite_runtime_free(CBoxliteRuntime* runtime);
```

#### Runtime directory mounts (release candidate)

Call `boxlite_box_mount_add` for a host directory or
`boxlite_box_mount_add_managed_volume` for a local volume selected by id or name.
Its `sub_path` argument mounts one existing directory of the volume; pass NULL
for the whole volume.
Use `boxlite_box_mount_remove`, `boxlite_box_mount_list`, and `boxlite_box_mount_get`
for either source. Drain the runtime for the `CBoxMountCb` result: JSON for add,
list and get (JSON `null` for an absent target or a completed removal), or a typed
error. Both pointers are borrowed until the callback returns.
A NULL callback, NULL input string, or invalid UTF-8 returns `InvalidArgument` without
a callback; a retained Box handle answers `Stopped` synchronously after runtime
shutdown or closure.
Input strings are required and copied before returning. Mount JSON contains
`source`, `target`, `read_only`, and `state`. Volume entries have an empty `source`
and `managed_volume` containing the volume id; a mount of one directory of a
volume also carries `sub_path`.

For a local Box with a custom kernel, pass `"custom-kernel"` to
`boxlite_runtime_new_experimental`. Mount states, lazy removal and REST sources follow the
[CLI contract](../../docs/reference/cli/README.md#boxlite-mount); none of these calls
starts a Box. Ending a caller's wait does not cancel an admitted operation, and callback
user data must stay valid until completion is delivered or the runtime is freed.

#### Box Lifecycle

VMM selection lives on `CAdvancedBoxOptions` (local runtime only; REST rejects it):
`boxlite_advanced_options_set_vmm(advanced, "native", &error)` selects
`"libkrun"` (default) or `"native"` (`NULL` or `""` resets to default; invalid
values return `InvalidArgument`). `CBoxInfo.vmm` reports the persisted VMM
as an owned C string (`NULL` over REST), freed by `boxlite_free_box_info`.

Nested virtualization is a creation option:
`boxlite_advanced_options_set_nested_virtualization(advanced, 1)` requires runtime
experimental authorization. Attach the advanced options before create; runtime
saves the existing BoxConfig. `boxlite_start_box` retains its original signature
and uses saved configuration. Passing `0` selects an ordinary new Box.

```c
// Create box (auto-started)
BoxliteErrorCode boxlite_create_box(
    CBoxliteRuntime* runtime,
    CBoxliteOptions* opts,
    CBoxHandle** out_box,
    CBoxliteError* out_error
);

// Start/restart a stopped box
BoxliteErrorCode boxlite_start_box(
    CBoxHandle* handle,
    CBoxliteError* out_error
);

// Stop box; a local runtime also removes it unless its options called
// boxlite_options_set_auto_delete_interval(opts, 0)
BoxliteErrorCode boxlite_stop_box(
    CBoxHandle* handle,
    CBoxliteError* out_error
);

// Remove box
BoxliteErrorCode boxlite_remove(
    CBoxliteRuntime* runtime,
    const char* id_or_name,
    int force,  // 1=remove even if running
    CBoxliteError* out_error
);

// Reattach to existing box
BoxliteErrorCode boxlite_get(
    CBoxliteRuntime* runtime,
    const char* id_or_name,      // Full ID or prefix
    CBoxHandle** out_handle,
    CBoxliteError* out_error
);

// Get box ID (caller must free with boxlite_free_string)
char* boxlite_box_id(CBoxHandle* handle);
```

#### Command Execution

```c
typedef struct BoxliteCommand {
    const char* command;      // Required
    const char* const* args;  // Argument array, or NULL
    int argc;
    const char* const* env_pairs; // [key0, value0, key1, value1, ...], or NULL
    int env_count;
    const char* workdir;      // Working directory, or NULL
    const char* user;         // User spec (e.g., "nobody", "1000:1000"), or NULL
    double timeout_secs;      // 0.0 = no timeout
    int tty;                  // 0 = no TTY, non-zero = TTY
} BoxliteCommand;

BoxliteErrorCode boxlite_execute(
    CBoxHandle* handle,
    const BoxliteCommand* cmd,
    void (*callback)(const char* text, int is_stderr, void* user_data),
    void* user_data,
    CExecutionHandle** out_execution,
    CBoxliteError* out_error
);

BoxliteErrorCode boxlite_execution_write(CExecutionHandle* execution, const char* data, int len, CBoxliteError* out_error);
BoxliteErrorCode boxlite_execution_wait(CExecutionHandle* execution, int* out_exit_code, CBoxliteError* out_error);
BoxliteErrorCode boxlite_execution_kill(CExecutionHandle* execution, CBoxliteError* out_error);
BoxliteErrorCode boxlite_execution_resize_tty(CExecutionHandle* execution, int rows, int cols, CBoxliteError* out_error);
void boxlite_execution_free(CExecutionHandle* execution);
```

> **Strict `BoxliteCommand` validation:** Both `boxlite_box_exec`
> and `boxlite_box_exec_with_options` reject `NULL` or invalid UTF-8 `command`,
> negative `argc`/`env_count` (or positive counts with `NULL` pointers, including
> `env_count == 1`), any `NULL` or invalid UTF-8 entry in `args[0..argc)` or
> paired `env_pairs[0..env_count-(env_count%2))` (`env_count` counts string
> entries, not pairs, and an odd trailing element is not read), and invalid
> UTF-8 `workdir`/`user` with `InvalidArgument` before starting the command.

**Example: structured command with options**

```c
const char* env[] = {"MY_VAR", "hello"};
BoxliteCommand cmd = {
    .command = "pwd",
    .args = NULL,
    .argc = 0,
    .env_pairs = env,
    .env_count = 2,
    .workdir = "/tmp",
    .user = "nobody",
    .timeout_secs = 30.0,
};
CExecutionHandle* execution = NULL;
int exit_code;
if (boxlite_execute(box, &cmd, my_callback, NULL, &execution, &error) == Ok) {
    boxlite_execution_wait(execution, &exit_code, &error);
    boxlite_execution_free(execution);
}
```

#### Synchronous Non-Interactive Execution

Set `sync` in `CExecOptions` to run a non-interactive command to completion:

```c
CExecOptions options = {.sync = 1, .max_output_bytes = 4096};
CExecutionHandle* execution = NULL;
if (boxlite_box_exec_with_options(box, &cmd, &options, &execution, &error) == Ok) {
    boxlite_execution_on_result(execution, on_result, user_data, &error);
    boxlite_execution_free(execution);  // the command keeps running
}
```

`on_result` receives one `CSyncExecResult*` via the runtime event queue
(`boxlite_runtime_drain`). These fields apply, and `cmd->tty` must be `0`:

| Field | `0` means | Other valid values |
|-------|-----------|--------------------|
| `options.max_output_bytes` | 1 MiB per stream | `1024..=10485760` |
| `cmd->timeout_secs` | 30 seconds | `0.1..=300.0` seconds |

On success, the callback owns `result`, where `stdout_text` and `stderr_text`
are always non-NULL and NUL-terminated (`len + 1` bytes allocated), while
`stdout_len` and `stderr_len` store the exact byte lengths of the returned UTF-8
text (preserving any interior NULs; after lossy UTF-8 conversion this may differ
from the raw guest byte count); check `stdout_truncated` / `stderr_truncated`
and `error_message` (NULL when absent), and release `result` with
`boxlite_free_sync_exec_result` (NULL-safe). On failure (including timeout),
`result` is `NULL` and `error` is borrowed; check `error` before reading
`result`.

#### Live Execution Discovery and Recovery

`boxlite_box_executions_list(box, cb, user_data, &error)` queues a live guest query.
Drain the runtime as for other async operations. On success the callback owns
the `CExecutionInfoList*` and must free it with
`boxlite_free_execution_info_list`. Each record has `execution_id` (canonical
guest ID), `argv`/`argc`, `started_at` (Unix milliseconds), `tty`, and
`is_main_session`. The main process is included; completed executions disappear.
Listing never boots a box; a stopped/unstarted box returns an empty list, and
a paused box returns an invalid-state error.

`boxlite_execution_id(execution)` returns an owned ID string; release it with
`boxlite_free_string`. `boxlite_box_executions_get(box, id, &execution, &error)`
synchronously recovers control without taking stdin/stdout/stderr. The existing
wait, kill, signal, and TTY resize callback APIs work on that handle, even while
another client reads output. Freeing recovered controls does not kill the
process.

`boxlite_box_executions_attach(box, id, &execution, &error)` synchronously opens
live streams for an existing ID without starting the box. Register stdout,
stderr, and exit callbacks as for `boxlite_box_exec`. If a reader is already
active, attach reports a conflict without stealing its output. A new client can
attach after the former reader disconnects. Attachment includes available buffered
output; it does not guarantee a complete historical log.
Freeing an attached handle releases its reader without killing the process.

`boxlite_box_executions_attach_read_only` is the same attach without a stdin
channel. Prefer it when the client only reads: freeing a stdin attach sends a
stdin close to the guest, which a process reading stdin sees as EOF and may act
on.

#### Network Tunnels

```c
BoxliteErrorCode boxlite_box_network(
    CBoxHandle* handle,
    CBoxNetworkHandle** out_network,
    CBoxliteError* out_error
);
void boxlite_network_free(CBoxNetworkHandle* network);

BoxliteErrorCode boxlite_socket_address_parse(
    const char* address,
    struct sockaddr_storage* out_address,
    CBoxliteError* out_error
);

BoxliteErrorCode boxlite_network_tunnel(
    CBoxNetworkHandle* network,
    const struct sockaddr_storage* target,
    const BoxliteTunnelOptions* options,
    CBoxTunnelHandle** out_tunnel,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_network_revoke_tunnel(
    CBoxNetworkHandle* network,
    uint16_t port,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_tunnel_uri(
    CBoxTunnelHandle* tunnel,
    char** out_uri,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_tunnel_connect(
    CBoxTunnelHandle* tunnel,
    int32_t* out_fd,
    CBoxliteError* out_error
);
void boxlite_tunnel_free(CBoxTunnelHandle* tunnel);
```

Each `CBoxTunnelHandle` is one-shot. Choose `boxlite_tunnel_connect()` or
`boxlite_tunnel_forward()`; either consumes the prepared tunnel.
`boxlite_tunnel_uri()` reports where a remotely served tunnel can be reached, as
an allocated string the caller frees with `boxlite_free_string()`. It writes NULL
for a local tunnel.

Create a target with the system's `sockaddr_storage` and the numeric address parser:

```c
struct sockaddr_storage target;
CBoxliteError error = {0};
BoxliteErrorCode rc = boxlite_socket_address_parse("127.0.0.1:3000", &target, &error);
if (rc != Ok) {
    /* Inspect error.message, then release it with boxlite_error_free(). */
    return rc;
}
BoxliteTunnelOptions options = { .is_public = false };
CBoxTunnelHandle* tunnel = NULL;
rc = boxlite_network_tunnel(network, &target, &options, &tunnel, &error);
```

The parser accepts numeric `IPv4:port` and `[IPv6]:port`, performs no DNS lookup,
and leaves output unchanged on error. Storage belongs to the caller and needs no
cleanup. Pass a complete `sockaddr_storage`, never a cast pointer to a smaller
`sockaddr_in` or `sockaddr_in6`. Tunnel targets must have a loopback or guest IP,
a nonzero port, and zero IPv6 scope/flow information. Address and options are borrowed
only for the call. NULL `options` defaults to public; set `is_public = false` for
private cloud access. This replaces the custom target and JSON options arguments;
`BoxliteSocketAddress` remains the separate TCP/Unix listener input to `forward`.
Read `uri`, `isPublic`, and `token`
with `boxlite_tunnel_descriptor()`, before or after connect/forward consumes the
handle, freeing its JSON with `boxlite_free_string()`. Only creation returns a full token; later preparations
return a mask. Forwarding reuses the declaration and authenticates CONNECT with
the runtime's API key or JWT; it never recreates a revoked tunnel.

This differs from `boxlite_options_add_port()`, which creates a persistent,
local-only host listener that accepts repeated connections.

#### Domains

On a hosted runtime the organization can route a name of its own
(`demo.apps.example`) to a box port; see
[Domains](../../docs/concepts/networking.md#domains). These calls block until
the server answers.

```c
BoxliteErrorCode boxlite_runtime_domains(
    CBoxliteRuntime* runtime,
    CBoxliteDomainHandle** out_handle,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_domain_list(
    CBoxliteDomainHandle* handle,
    CDomainList** out_list,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_domain_bind(
    CBoxliteDomainHandle* handle,
    const char* domain,
    const CDomainTarget* target,
    CDomain** out_domain,
    CBoxliteError* out_error
);
BoxliteErrorCode boxlite_domain_unbind(
    CBoxliteDomainHandle* handle,
    const char* domain,
    CBoxliteError* out_error
);
void boxlite_free_domain_handle(CBoxliteDomainHandle* handle);
void boxlite_free_domain(CDomain* domain);
void boxlite_free_domain_list(CDomainList* list);
```

A target is `{ .type = BoxliteDomainTargetBox, .box = "web-a", .port = 3000 }`;
`box` takes an id or name. In a returned `CDomain`, `hostname` is the full hostname
and there is no short `name`. Box targets have `target.box` and `target.port`;
`BoxliteDomainTargetApp` targets have `target.app`. Inactive reference
pointers are NULL; both are NULL while unbound. Initialize unused input fields
to zero. Hosted Cloud Apps bind the App's main environment.
`boxlite_domain_bind()` and `boxlite_domain_unbind()` require an owned full hostname.
Request new names in Dashboard > Domains before binding. A local runtime answers
`Unsupported`. The changed domain structures require rebuilding C consumers.

Release the management handle with `boxlite_free_domain_handle()`, the result
of `boxlite_domain_bind()` with `boxlite_free_domain()`, and the result of
`boxlite_domain_list()` with `boxlite_free_domain_list()`. The list owns its
entries; do not free them individually. These functions release local SDK
resources and leave domain bindings intact. Use `boxlite_domain_unbind()` to
stop routing a domain.

#### Streaming File Uploads

```c
// Cancel an in-flight copy-in stream and wake any writer blocked on backpressure
void boxlite_copy_in_cancel(const CBoxCopyInStream* stream);
```

`boxlite_copy_in_cancel()` is safe to call concurrently with
`boxlite_copy_in_write()`, `boxlite_copy_in_close()`,
or `boxlite_copy_in_abort()`; free the stream with `boxlite_copy_in_free()` only
after those calls and `boxlite_copy_in_cancel()` have all returned.

#### Discovery & Introspection

```c
// List all boxes
BoxliteErrorCode boxlite_list_info(
    CBoxliteRuntime* runtime,
    CBoxInfoListCb cb,
    void* user_data,
    CBoxliteError* out_error
);

// Get specific box info
BoxliteErrorCode boxlite_get_info(
    CBoxliteRuntime* runtime,
    const char* id_or_name,
    CBoxInfoCb cb,
    void* user_data,
    CBoxliteError* out_error
);

// Get box info from handle
BoxliteErrorCode boxlite_box_info(
    CBoxHandle* handle,
    CBoxInfoCb cb,
    void* user_data,
    CBoxliteError* out_error
);

// Per-box metrics
BoxliteErrorCode boxlite_box_metrics(
    CBoxHandle* handle,
    CBoxMetrics* out_metrics,
    CBoxliteError* out_error
);
```

`CBoxInfo.network` is an owned `CNetworkInfo*` and is `NULL` when network
metadata is unavailable. `CNetworkInfo` exposes a `COutboundNetworkInfo`/`CInboundNetworkInfo` per
direction (`outbound`, `inbound`) — each with `mode`, the `allow_net` string
array and count — plus a nullable `CPublishedPortList*`. The deprecated
top-level `mode`, `allow_net` and `allow_net_count` fields remain at their
pre-split offsets and alias `outbound`, so callers built against the old header
keep working; they are borrowed views and must not be freed separately. A `NULL`
`published_ports` pointer means the current handle does not know the bindings,
a non-`NULL` list with `count == 0` means there are no active publications, and
a populated list contains typed `CPublishedPort` entries with `guest_port`,
`host_ip`, `host_port`, and `protocol`.

Call `boxlite_options_add_network_deny(opts, "private.example.com:443")` to
add an exclusion. A denial takes precedence over an allow. Read the saved
exclusions from `info->network->deny_net` and `info->network->deny_net_count`.

For `boxlite_network_update_outbound`, include active denials or explicitly
clear both lists with `{"mode":"enabled","allow_net":[],"deny_net":[]}`.
Omitting `allow_net` also clears the allowlist.

The network pointer and every nested array and string are borrowed from their
enclosing `CBoxInfo`; do not free them separately. Info callbacks own their
result and must call `boxlite_free_box_info()` or
`boxlite_free_box_info_list()` to release the complete object graph. All info
operations complete asynchronously through `boxlite_runtime_drain()`.

### Error Handling

The C SDK introduces structured error handling with error codes and detailed messages.

Async box lifecycle operations (`boxlite_create_box`, `boxlite_get_or_create_box`,
`boxlite_start_box`, `boxlite_stop_box`, `boxlite_get`, and `boxlite_remove`) catch
unexpected task panics and enqueue a `BoxliteErrorCode::Internal` error event through
`boxlite_runtime_drain()` so waiting callbacks always complete instead of hanging.

#### Error Codes

```c
typedef enum BoxliteErrorCode {
    Ok = 0,               // Success
    Internal = 1,         // Internal error
    NotFound = 2,         // Resource not found
    AlreadyExists = 3,    // Resource already exists
    InvalidState = 4,     // Invalid state for operation
    InvalidArgument = 5,  // Invalid argument
    Config = 6,           // Configuration error
    Storage = 7,          // Storage error
    Image = 8,            // Image error
    Network = 9,          // Network error
    Execution = 10,       // Execution error
    Stopped = 11,         // Resource stopped
    Engine = 12,          // Engine error
    Unsupported = 13,     // Unsupported operation
    Database = 14,        // Database error
    Portal = 15,          // Portal/communication error
    Rpc = 16,             // RPC error
    RpcTransport = 17,    // RPC transport error
    Metadata = 18,        // Metadata error
    UnsupportedEngine = 19, // Unsupported engine error
} BoxliteErrorCode;
```

#### Error Struct

```c
typedef struct CBoxliteError {
    BoxliteErrorCode code;  // Error code for programmatic handling
    char* message;           // Detailed message (NULL if none)
} CBoxliteError;
```

#### Error Handling Patterns

**Pattern 1: Basic Check**

```c
CBoxliteError error = {0};
BoxliteErrorCode code = boxlite_simple_new("alpine:3.19", 0, 0, &box, &error);

if (code != Ok) {
    fprintf(stderr, "Error %d: %s\n", error.code, error.message);
    boxlite_error_free(&error);
    return 1;
}

// Success path
boxlite_simple_free(box);
```

**Pattern 2: Switch on Error Code**

```c
CBoxliteError error = {0};
BoxliteErrorCode code = boxlite_get(runtime, "box-id", &box, &error);

switch (code) {
    case Ok:
        // Success
        break;
    case InvalidArgument:
        printf("Invalid argument: %s\n", error.message);
        break;
    case NotFound:
        printf("Resource not found: %s\n", error.message);
        break;
    default:
        printf("Error %d: %s\n", error.code, error.message);
}

boxlite_error_free(&error);
```

**Pattern 3: Retry Logic**

```c
int retries = 3;
for (int i = 0; i < retries; i++) {
    code = boxlite_simple_new(..., &error);
    if (code == Ok) {
        break;  // Success
    }

    printf("Retry %d/%d failed: %s\n", i+1, retries, error.message);
    boxlite_error_free(&error);

    if (code == InvalidArgument || code == Unsupported) {
        break;  // Non-retryable errors
    }
    sleep(1);  // Backoff
}
```

---

## Complete API Reference

For the full API reference with detailed parameter tables and code examples, see:

**[C SDK API Reference](docs/reference/c/README.md)**

---

## Examples

The `examples/c/` directory contains 8 examples:

| Example                 | Description                                         |
| ----------------------- | --------------------------------------------------- |
| `simple_api_demo.c`     | Quick start with Simple API                         |
| `execute.c`             | Command execution with streaming output             |
| `shutdown.c`            | Runtime shutdown with multiple boxes                |
| `01_lifecycle.c`        | Complete box lifecycle (create/stop/restart/remove) |
| `02_list_boxes.c`       | Discovery, introspection, ID prefix lookup          |
| `03_streaming_output.c` | Real-time output handling with callbacks            |
| `04_error_handling.c`   | Error codes, retry logic, graceful degradation      |
| `05_metrics.c`          | Runtime and per-box metrics                         |

### Building and Running Examples

```bash
cd examples/c
mkdir -p build && cd build
cmake ..
make

# Run any example
./simple_api_demo
./01_lifecycle
./05_metrics
```

---

## Memory Management

### Rules

1. **All allocated strings must be freed**
   - `boxlite_box_id()` → `boxlite_free_string()`

2. **Error structs must be freed**
   - `CBoxliteError` → `boxlite_error_free()`

3. **Results must be freed**
   - `CBoxliteExecResult` → `boxlite_result_free()`
   - `CBoxInfo` → `boxlite_free_box_info()`
   - `CBoxInfoList` → `boxlite_free_box_info_list()`
   - `CImagePullResult` → `boxlite_free_image_pull_result()`
   - `CImageInfoList` → `boxlite_free_image_info_list()`
   - `CImageDetail` → `boxlite_free_image_detail()`

4. **Handles have specific free functions**
   - `CBoxliteRuntime` → `boxlite_runtime_free()` (auto-frees all boxes)
   - `CBoxHandle` → `boxlite_box_free()`
   - `CBoxliteSimple` → `boxlite_simple_free()`

5. **All cleanup functions are NULL-safe**

### Common Patterns

**String output:**

```c
char* id = boxlite_box_id(box);
printf("ID: %s\n", id);
boxlite_free_string(id);  // MUST free
```

**Error handling:**

```c
CBoxliteError error = {0};
BoxliteErrorCode code = boxlite_simple_new(..., &error);
if (code != Ok) {
    fprintf(stderr, "%s\n", error.message);
    boxlite_error_free(&error);  // MUST free
}
```

**Execution results:**

```c
CBoxliteExecResult* result;
boxlite_simple_run(..., &result, &error);
printf("Output: %s\n", result->stdout_text);
boxlite_result_free(result);  // MUST free
```

### Memory Leak Detection

Use valgrind (Linux) or Instruments (macOS) to detect leaks:

```bash
# Linux
valgrind --leak-check=full ./my_app

# macOS
leaks -atExit -- ./my_app
```

---

## Threading & Safety

### Thread Safety

- ✅ **`CBoxliteRuntime` is thread-safe** - Multiple threads can call runtime functions concurrently
- ⚠️ **`CBoxHandle` is NOT thread-safe** - Don't share box handles across threads
- ⚠️ **`CBoxliteSimple` is NOT thread-safe** - Don't share simple boxes across threads

### Best Practices

**Safe: One runtime, multiple threads**

```c
CBoxliteRuntime* runtime = NULL;
CBoxliteError error = {0};
boxlite_runtime_new(NULL, NULL, 0, &runtime, &error);

// Thread 1
CBoxHandle* box1 = NULL;
CBoxliteOptions* opts1 = NULL;
boxlite_options_new("alpine:3.19", &opts1, &error);
boxlite_create_box(runtime, opts1, &box1, &error);
boxlite_options_free(opts1);

// Thread 2
CBoxHandle* box2 = NULL;
CBoxliteOptions* opts2 = NULL;
boxlite_options_new("alpine:3.19", &opts2, &error);
boxlite_create_box(runtime, opts2, &box2, &error);
boxlite_options_free(opts2);
```

**Unsafe: Sharing box handle across threads**

```c
CBoxHandle* box = NULL;
boxlite_create_box(runtime, opts, &box, &error);

// Thread 1
boxlite_execute(box, &cmd1, ...);  // UNSAFE

// Thread 2
boxlite_execute(box, &cmd2, ...);  // UNSAFE
```

**Safe: Per-thread boxes**

```c
void* thread_func(void* arg) {
    CBoxliteRuntime* runtime = (CBoxliteRuntime*)arg;
    CBoxHandle* box = NULL;
    CBoxliteError error = {0};
    CBoxliteOptions* opts = NULL;
    boxlite_options_new("alpine:3.19", &opts, &error);
    boxlite_create_box(runtime, opts, &box, &error);
    boxlite_options_free(opts);
    int exit_code = 0;
    const char* args[] = {"hello"};
    BoxliteCommand cmd = {.command = "/bin/echo", .args = args, .argc = 1};
    CExecutionHandle* execution = NULL;
    if (boxlite_execute(box, &cmd, NULL, NULL, &execution, &error) == Ok) {
        boxlite_execution_wait(execution, &exit_code, &error);
        boxlite_execution_free(execution);
    }
    boxlite_stop_box(box, &error);
    return NULL;
}
```

### Callback Execution

Callbacks are invoked on the **calling thread**. Do not block in callbacks.

---

## Platform Support

### Supported Platforms

| Platform | Architecture          | Status           | Requirements                      |
| -------- | --------------------- | ---------------- | --------------------------------- |
| macOS    | ARM64 (Apple Silicon) | ✅ Full support  | macOS 11.0+, Hypervisor.framework |
| macOS    | x86_64 (Intel)        | ❌ Not supported | N/A                               |
| Linux    | x86_64                | ✅ Full support  | KVM enabled                       |
| Linux    | ARM64 (aarch64)       | ✅ Full support  | KVM enabled                       |
| Windows  | Any                   | ❌ Not supported | Use WSL2                          |

### Platform-Specific Notes

**macOS:**

- Requires Hypervisor.framework (built-in on macOS 11.0+)
- Intel Macs are not supported
- Dylib search paths: use `install_name_tool` or `DYLD_LIBRARY_PATH`

**Linux:**

- Requires KVM kernel module: `sudo modprobe kvm kvm_intel` (or `kvm_amd`)
- Check support: `kvm-ok` or `lsmod | grep kvm`
- Library search paths: use `LD_LIBRARY_PATH` or `ldconfig`

**Windows:**

- Use WSL2 (Windows Subsystem for Linux 2)
- Follow Linux instructions inside WSL2

---

## Migration Guide

### Unreleased

**Breaking change for sync exec:** `boxlite_box_exec_sync` is replaced by
`boxlite_box_exec_with_options` plus `boxlite_execution_on_result`. See
[Synchronous Non-Interactive Execution](#synchronous-non-interactive-execution).
`boxlite_box_exec` and `BoxliteCommand` are unchanged, so its callers need no edits.

**Breaking change for agents:** `CAgentSendOptions` gains `model` and `reasoning`
at its end, changing the struct layout. Recompile any consumer that passes it,
and set both to `NULL` to keep the agent's model.

**Breaking Changes:**

- `boxlite_options_add_volume` is renamed `boxlite_options_add_bind_mount`, and
  the new `boxlite_options_add_managed_volume` mounts a managed volume by its
  server-assigned id or its name. The two mount origins are distinct: a host
  path is local-runtime only, a managed volume REST-runtime only.
- `boxlite_volume_create` takes a new `const char *name` as its second
  argument, before the callback. Pass `NULL` for an unnamed volume. A non-NULL
  name that is not valid UTF-8 returns `InvalidArgument` rather than silently
  creating an unnamed volume.
- `CVolumeInfo` gains a `name` field between `id` and `created_at`, changing
  the struct layout. Recompile any consumer that reads it; the field is a
  heap-owned string released by the existing
  `boxlite_free_volume_info` / `boxlite_free_volume_info_list`.
- `boxlite_options_add_port` signature changed. Parameters are now host-first
  (matching `PortSpec`, the other SDKs, and Docker's `host:guest` convention),
  ports are `uint16_t`, the new `BoxlitePortProtocol` enum and a nullable
  `host_ip` bind address were added, and the function returns
  `BoxliteErrorCode` instead of `void`.
- `boxlite_box_info` intentionally breaks the C ABI: metadata lookup is now
  asynchronous, so the `CBoxInfo **out_info` argument was replaced by a
  `CBoxInfoCb` callback and `void *user_data`. `Ok` means the request was
  queued; call `boxlite_runtime_drain()` to dispatch the callback. On success,
  the callback owns the `CBoxInfo *` and must release it with
  `boxlite_free_box_info()`.
- `boxlite_copy_into`, `boxlite_copy_out` and `boxlite_copy_out_start` no
  longer flatten a directory source. The C bindings - and the Go SDK built on
  them - copied a directory's contents where the Rust, Python and Node SDKs
  copied the directory itself. `boxlite_copy_into` and `boxlite_copy_out` now
  land a directory as `docker cp` does: it becomes a destination that does not
  exist, and lands under its own name in one that does. End the source path
  with `/.` to copy only the contents either way, as before.
- `boxlite_copy_in_start` no longer takes a source shape (`bool
  source_is_dir`, later `BoxliteCopySourceKind source_kind`), and
  `boxlite_copy_out_start` no longer reports one through `out_source_kind`;
  `BoxliteCopySourceKind` is gone. The archive's first entry says whether it
  holds a file or a directory, and the receiver lands it by that, as
  `docker cp` does. A guest from before this change, sent no shape, spools
  the upload and caps it at 512 MiB.

Before:

```c
boxlite_options_add_volume(opts, "/host/data", "/data", 0);
boxlite_volume_create(handle, on_created, user_data, &err);
```

After:

```c
/* host bind (local runtime) */
boxlite_options_add_bind_mount(opts, "/host/data", "/data", 0);
/* managed volume by id or name (REST runtime) */
boxlite_options_add_managed_volume(opts, "my-data", "/data", 0);
/* cloud volume root or subdirectory; RW may create a missing subpath */
boxlite_options_add_bind_mount_subdir(
    opts, "/mnt/boxlite-volume-id", "/workspace", "team/backend", 0
);
/* the same boundary, read-only; never creates or modifies the volume */
boxlite_options_add_bind_mount_subdir(
    opts, "/mnt/boxlite-volume-id", "/workspace", "team/backend", 1
);

boxlite_volume_create(handle, "my-data", on_created, user_data, &err);
boxlite_volume_create(handle, NULL, on_created, user_data, &err);  /* unnamed */
```

Before:

```c
boxlite_options_add_port(opts, 80, 8080);  /* guest, host */
```

After:

```c
boxlite_options_add_port(opts, 8080, 80, BoxlitePortProtocolTcp, NULL);  /* host, guest */
```

Before:

```c
CBoxInfo *info = NULL;
boxlite_box_info(box, &info, &error);
```

After:

```c
boxlite_box_info(box, on_info, user_data, &error);
while (!request_done) {
    boxlite_runtime_drain(runtime, -1, &error);
}
```

Before:

```c
boxlite_copy_in_start(handle, "/dst", BoxliteCopySourceKindDir, copy_cb, user_data, &error);
int32_t kind;
CBoxCopyOutStream *out = boxlite_copy_out_start(handle, "/src", &kind, &error);
```

After:

```c
boxlite_copy_in_start(handle, "/dst", copy_cb, user_data, &error);
CBoxCopyOutStream *out = boxlite_copy_out_start(handle, "/src", &error);
```

### From 0.1.x to 0.2.0

**Breaking Changes:**

- Simple API added (new feature, backward compatible)
- Error handling enhanced (new `CBoxliteError` struct, backward compatible with old API)

**No code changes required** if using old API. Existing programs will continue to work.

**Recommended migrations:**

**1. Simple use cases → Simple API**

Before (0.1.x):

```c
char* error = NULL;
CBoxliteRuntime* runtime = boxlite_runtime_new(NULL, &error);
CBoxHandle* box = boxlite_create_box(runtime, opts, &error);
old_execute_api(box, "/bin/echo", args, NULL, NULL, &error);
boxlite_stop_box(box, &error);
boxlite_runtime_free(runtime);
```

After (0.2.0):

```c
CBoxliteSimple* box;
CBoxliteError error = {0};

boxlite_simple_new("alpine:3.19", 0, 0, &box, &error);
const char* args[] = {"hello", NULL};
CBoxliteExecResult* result;
boxlite_simple_run(box, "/bin/echo", args, 1, &result, &error);
boxlite_result_free(result);
boxlite_simple_free(box);
```

**2. Error handling → Structured errors**

Before:

```c
char* error = NULL;
if (!runtime) {
    fprintf(stderr, "Error: %s\n", error);
    // Parse error string to understand type
}
```

After:

```c
CBoxliteError error = {0};
if (code != Ok) {
    switch (error.code) {
        case NotFound:
            // Handle not found
            break;
        case InvalidArgument:
            // Handle invalid argument
            break;
    }
    boxlite_error_free(&error);
}
```

---

## Troubleshooting

### Library Not Found

**Error:** `dyld: Library not loaded: @rpath/libboxlite.dylib`

**Solution:**

```bash
# macOS: Add RPATH to executable
install_name_tool -add_rpath /path/to/lib my_app

# Linux: Set LD_LIBRARY_PATH
export LD_LIBRARY_PATH=/path/to/lib:$LD_LIBRARY_PATH
```

### Box Creation Fails

**Error:** `Failed to create box: Image error: ...`

**Solutions:**

1. Check internet connection (for image pull)
2. Verify image name: `"alpine:3.19"` (not `alpine:3.19` without quotes)
3. Check disk space: `df -h ~/.boxlite`
4. Enable debug logs: `RUST_LOG=debug ./my_app`

### KVM Not Available (Linux)

**Error:** `UnsupportedEngine` or `kvm: Permission denied`

**Solutions:**

```bash
# Check KVM support
kvm-ok

# Load KVM module
sudo modprobe kvm kvm_intel  # or kvm_amd

# Add user to kvm group
sudo usermod -aG kvm $USER
newgrp kvm
```

### Crash on Apple Intel Mac

**Error:** Segmentation fault or `UnsupportedEngine`

**Solution:** Intel Macs are not supported. Use ARM64 Mac or Linux.

### Memory Leaks

**Run valgrind:**

```bash
valgrind --leak-check=full --show-leak-kinds=all ./my_app
```

**Common causes:**

- Not freeing strings: `boxlite_box_id()`
- Not freeing errors: `boxlite_error_free()`
- Not freeing results: `boxlite_result_free()` and typed list/info structs

### High Memory Usage

**Check box count:**

```c
CRuntimeMetrics metrics = {0};
CBoxliteError error = {0};
boxlite_runtime_metrics(runtime, &metrics, &error);
printf("Running boxes: %d\n", metrics.num_running_boxes);
```

**Reduce memory per box:**

```c
// Simple API: Can't configure (uses defaults)
// Use native API instead:
CBoxliteOptions* opts = NULL;
boxlite_options_new("alpine:3.19", &opts, &error);
boxlite_options_set_memory(opts, 256);
```

### Command Hangs

**Possible causes:**

1. Command waiting for input (use non-interactive commands)
2. Large output without callback (output buffer full)
3. Deadlock in callback function

**Solutions:**

- Use streaming callback for large output
- Don't block in callbacks
- Set command timeout (future feature)

---

## Architecture

The C SDK is a thin wrapper around the Rust `boxlite` crate:

```text
sdks/c/src/lib.rs
  ↓ (exports C ABI)
sdks/c/src/runtime.rs    (runtime management)
sdks/c/src/box_handle.rs (box lifecycle)
sdks/c/src/exec.rs       (command execution)
sdks/c/src/images.rs     (image operations)
sdks/c/src/info.rs       (box info)
sdks/c/src/metrics.rs    (metrics)
sdks/c/src/copy.rs       (file copy)
  ↓ (wraps)
boxlite/src/runtime/
```

- Built as the `boxlite-c` crate to produce `cdylib`/`staticlib`
- Header auto-generated from Rust code using `cbindgen`
- Typed structs are used for complex inputs and outputs
- Maintains same functionality as Rust API

### Development

**Rebuilding Header:**

```bash
cargo build -p boxlite-c
# Outputs: sdks/c/include/boxlite.h
```

**Adding New Functions:**

1. Add implementation to the appropriate file in `sdks/c/src/`
2. Add the exported C symbol in the same domain module
3. Rebuild: `cargo build -p boxlite-c`
4. Header is automatically updated

**Testing:**
See `sdks/c/tests/` for the test suite.

- `make test:unit:ffi` runs the Rust-side FFI tests; `make test:unit:c` and `make test:integration:c` build and run the C tests. `FILTER=<pattern>` narrows each.
- Rust FFI tests borrowing runtime out-pointers should use `runtime.as_ref().expect(...)` at the borrow site, making the non-null precondition explicit to static analysis. Keep the allocation alive through the reference's last use, then free the runtime; a null check alone does not establish pointer validity.
- `make test:unit:ffi FILTER=checkpoint` exercises checkpoint create/list/get/import/remove through loopback HTTP and the real post-and-drain queue, including callback-owned metadata, Box handles and errors. Native binding coverage runs these Rust FFI tests alongside the C executable tests; no VM is needed.
- `make test:unit:ffi FILTER=c_agent_identity` checks that Agent identity getters return strings that outlive the handle and that invalid inputs clear any supplied output. The tests run without a VM.
- `make test:unit:c FILTER=agents` obtains a live Box handle from a loopback REST server, validates the agent-create POST and JSON body, and checks the successful callback and returned agent ID. It also verifies namespace and agent release and synchronous input errors without starting a VM. Null-handle checks alone cannot cover namespace ownership.
- `BOXLITE_TEST_OPENCODE_BINARY=/absolute/path/to/opencode make test:integration:c:agents` runs a compiled C caller and Rust agent against the same scripted model in separate local VMs. It compares result fields and the first event, checks C getters, and verifies that OpenCode steering rejects explicit idempotency keys. The binary must be OpenCode 2.2.2 for the guest's Linux architecture and glibc.
- C integration tests pin `alpine:3.19`, which avoids drifting to the latest Alpine release line; the tag still receives patch updates, so it does not guarantee an immutable userland. `test_ssh_integration.c` pulls it through the same registry mirrors the Python and Node suites use.
- `FREE_STR_CALLS` counts string frees across the whole test process. A Rust test that frees a counted FFI payload, or reads the counter, must hold `FREE_STR_LOCK` for as long as it does so, even if it never reads the counter. Without the lock, plain `cargo test` threads count its frees in another test's delta. nextest's process-per-test runs hide this.

---

## License

Apache-2.0

---

## Links

- **[C SDK API Reference](docs/reference/c/README.md)** - Complete function reference
- **[C Quick Start](docs/getting-started/quickstart-c.md)** - 5-minute guide
- **Examples:** `examples/c/`
- **Tests:** `sdks/c/tests/`
