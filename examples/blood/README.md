# BoxLite Blood examples

## TL;DR

Run `make test:examples:blood` from the repository root with [Blood 0.0.25 and the native prerequisites](../../sdks/blood/README.md#run-a-local-box). This builds the examples, runs them with isolated homes and starts a temporary loopback REST server. The first run pulls Alpine.

## Programs

| Program | What to check |
| --- | --- |
| [run_simplebox](01_getting_started/run_simplebox.blood) | One command changes directories. The next inherits the original directory. A pipeline sorts three lines. |
| [set_cmd_and_user](02_features/set_cmd_and_user.blood) | Set the entrypoint and arguments, then run as UID 1000 and as nobody. |
| [run_commands](08_rest_api/run_commands.blood) | Read separate REST output streams and exit code 42, then pass a command environment variable. |
| [configure_boxes](08_rest_api/configure_boxes.blood) | Compare the server's CPU and memory settings with the requested values and check the working directory. |

## Run one example

Build the [native libraries and export their paths](../../sdks/blood/README.md#1-build-the-native-libraries). From the repository root, use the program name as the middle part of the entry point.

```sh
out=$(mktemp -d)
blood build examples.run_simplebox.main -o "$out/run_simplebox"
"$out/run_simplebox"
```

For a REST example, set `BOXLITE_REST_URL` to your trusted server and supply `BOXLITE_REST_API_KEY` if it requires authentication. The server must support synchronous execution. Each program creates and stops a real Box.
