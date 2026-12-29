# BoxLite for Blood

## TL;DR

Use the experimental `boxlite` package to run synchronous commands and transfer files in one ephemeral Box, locally or through REST.

## Run a local Box

Use [Anomaly's Blood 0.0.25](https://github.com/anomalyco/blood/releases/tag/v0.0.25).
[Blood is pre-alpha](https://github.com/anomalyco/blood/blob/v0.0.25/README.md#L18-L26), so pin the compiler in your workspace.
You need a native build, the [C SDK prerequisites](../c/README.md#prerequisites) and hardware virtualization for local Boxes.

### 1. Build the native libraries

Run these commands from the BoxLite checkout. Keep the Blood package, C adapter and runtime on the same revision.

```sh
make setup:submodules
make dev:blood
export LIBRARY_PATH="$PWD/target/debug"
export BOXLITE_RUNTIME_DIR="$LIBRARY_PATH/runtime"
case "$(uname -s)" in
  Darwin) export DYLD_LIBRARY_PATH="$LIBRARY_PATH" ;;
  Linux)  export LD_LIBRARY_PATH="$LIBRARY_PATH" ;;
esac
```

[Usage reporting](../../docs/concepts/telemetry.md) defaults to on.
Set `BOXLITE_TELEMETRY=off` before running the app to opt out.

### 2. Create a workspace

The `allow_ffi` grant lets the package call the native libraries.

```sh
demo=$(mktemp -d)
mkdir "$demo/hello" "$demo/boxlite"
cp sdks/blood/package.blood sdks/blood/boxlite.blood "$demo/boxlite/"
cd "$demo"
cat > workspace.blood <<'EOF'
Workspace { members: ["hello", "boxlite"], toolchain: "0.0.25" }
EOF
cat > hello/package.blood <<'EOF'
Package {
    name: "hello"
    entry: "hello.main"
    deps: [Dep { name: "boxlite", allow_ffi: true }]
}
EOF
```

### 3. Write the program

Save this program as `hello/main.blood`. Schedule `close` immediately so an error in `exec` also triggers cleanup.

```blood
namespace hello

pub fn main() fails { boxlite.Error, std.sys.IoError } {
    provide { boxlite.Native, std.sys.Host } {
        let b = boxlite.SimpleBox.create("alpine:3.19")?
        defer boxlite.SimpleBox.close(move b)?
        let result = b.exec("echo", ["hello from Blood"])?
        std.sys.Stdio.write_out(result.stdout)?
    }
}

```

### 4. Run it

The first run pulls Alpine and prints `hello from Blood`.

```sh
blood check
blood build hello.main -o hello-app
./hello-app
```

## Add the SDK to an existing app

Build the native libraries as above. Set `revision` to the full GitHub commit SHA from `git rev-parse HEAD` in that checkout.
Run this command in your app's package directory and commit the resulting `package.lock`.

```sh
blood pkg add "github:boxlite-ai/boxlite@$revision" --name boxlite --path sdks/blood --allow-ffi
```

## Run commands

Each `SimpleBox` owns one Box and one runtime. A local runtime locks its home, so close it before opening another in the same `BOXLITE_HOME`.

`b.exec("echo", ["one two", ""])?` passes two arguments directly without shell expansion. Input strings reject embedded NUL.
To override the limits, pass `boxlite.ExecOptions { timeout_secs: 5.0, max_output_bytes: 4096 }` as the third argument.

| Option | Default | Inclusive range |
| --- | --- | --- |
| `timeout_secs` | 30 seconds | 0.1–300 seconds |
| `max_output_bytes` | 1 MiB per stream | 1 KiB–10 MiB per stream |

Check `exit_code` even on success. A nonzero guest exit returns an `ExecResult`, which can also carry an optional `error_message`.
The owned `stdout` and `stderr` strings preserve NUL and remain valid after close.

Check `stdout_truncated` and `stderr_truncated` separately. Local capture limits bytes before decoding UTF-8.
Cutting a code point can add `�`, so the returned text may exceed the byte limit.

## Set process defaults

Use `BoxOptions` for CPU and memory allocation, image entrypoint and arguments, and process defaults. Omitted resources inherit the runtime defaults.

[Fractional CPUs](../../docs/guides/resource-limits.md#cpu-configuration) require Linux with the jailer and cgroup v2 CPU controller on the execution host. Use whole CPUs locally on macOS.

When you supply a nonempty `entrypoint` or `cmd`, call `b.start()?` explicitly to launch it before calling `exec`. An ordinary command cannot implicitly launch your chosen main program. Empty lists leave the image defaults in effect.

```blood
let defaults = boxlite.ProcessOptions { cwd: .Some("/tmp"), env: [("MODE", "batch")] }
let options = boxlite.BoxOptions { process: defaults, cpus: .Some(2.0), memory_mib: .Some(512) }
let b = boxlite.SimpleBox.create("alpine:3.19", .Local, options)?
defer boxlite.SimpleBox.close(move b)?
let task = boxlite.ProcessOptions { cwd: .Some("/"), user: .Some("nobody") }
let once = b.exec("pwd", [], boxlite.ExecOptions {}, task)?
let next = b.exec("pwd")?
```

The first command prints `/` and the next prints `/tmp`.

Each command can also override individual environment variables. Keys must be nonempty and exclude `=`. Values may be empty.

`b.info()?` reads the Box ID, image, status, CPUs and memory limit. `b.metrics()?` reads command and error counts, CPU usage and memory usage in bytes. Both return independent snapshots that remain usable after close.

## Copy files

Pass the source path first. For example, with a host script at `source` and a new local destination at `destination`, this round trip renames the file in the guest.

```blood
b.copy_in(source, "/workspace/renamed.py")?
b.copy_out("/workspace/renamed.py", destination)?
```

Both methods use the [native copy defaults](../../src/boxlite/src/litebox/copy.rs). They copy directories recursively, preserve symlinks and **overwrite existing files**.

A new directory destination receives the source directory's contents. An existing directory receives the source under its original name. Use a trailing `/.` on the source, as in `b.copy_out("/workspace/.", destination)?`, to copy only the contents into an existing directory.

Use a path on the guest root filesystem such as `/workspace`. The guest mounts `/tmp` separately, so both directions reject it. Empty paths and embedded NUL fail in Blood before submission.

Keep host files alive until the call returns. If completion stalls, the destination may be partial and can still change. Close the Box before cleaning up host paths and verify the destination before retrying.

## Use REST

Pass a trusted HTTPS endpoint and a key from your application's configuration.
Replace the creation line in the example with the following code, supplying `url` and `key` as strings.

```blood
let remote = boxlite.RestOptions {
    url
    api_key: .Some(key)
    path_prefix: .Some("region/team")
}
let b = boxlite.SimpleBox.create("alpine:3.19", .Rest(remote))?
```

Omit `api_key` for an unauthenticated server and `path_prefix` for standard routes.
The example uses `/v1/region/team/boxes` and checks `/v1/config` for synchronous execution support.
Authenticated native failures retain their error code and omit server diagnostics that could echo credentials.

This also hides recovery IDs embedded in server error messages. A server might create a Box without confirming the requested CPU allocation or launch a command asynchronously despite a synchronous request. Check the server's Boxes and executions before retrying either operation.

## Cleanup and errors

Blood requires exactly one consuming `close`. Save `b.id()` first if you need it for recovery.

Close requests stop and releases the native handles even if stop fails.
Successful stop removes the local Box or asks the server to delete it after one second.

```text
SimpleBox → C adapter → libboxlite → local runtime or REST
    ↑           ↓
    └── owned result from the callback queue
```

Only the calling thread dispatches callbacks. If a callback fails to arrive within 15 minutes, the adapter refuses further submissions and keeps callback data alive.
[Runtime teardown](../c/include/boxlite.h#L1645-L1663) closes the queue before the adapter releases that data.

A lost reply can leave a Box running. Check the backend before retrying. The SDK never retries an ambiguous operation itself.

## Check the SDK

Run these targets from the repository root. The experimental compiler is optional, so `lint:all`, `test:unit:sdk` and `test:integration:sdk` omit Blood.

The unit tests use Python 3 for a loopback REST server and exercise native callback teardown.
The VM tests run serially in an isolated home. The [Blood examples](../../examples/blood/README.md) also exercise the local REST server.

```sh
make fmt:check:blood lint:blood
make test:unit:blood
make test:integration:blood
make test:examples:blood
```

Run `make test:network:blood` separately to install `six` inside a Python guest and import it in a second process. This test requires guest internet access. To check the C callback lifetime with AddressSanitizer, run `make test:unit:blood BLOOD_TEST_CFLAGS=-fsanitize=address`.
