# BoxLite for Blood

## TL;DR

Use the experimental `boxlite` package to run synchronous commands in one ephemeral Box, locally or through REST.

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
The integration test starts an Alpine VM with an isolated home.

```sh
make fmt:check:blood lint:blood
make test:unit:blood
make test:integration:blood
```
