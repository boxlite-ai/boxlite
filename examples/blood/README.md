# BoxLite Blood examples

## TL;DR

Run `make test:examples:blood` from the repository root with [Blood 0.0.25 and the native prerequisites](../../sdks/blood/README.md#run-a-local-box). This builds the examples, runs them with isolated homes and starts a temporary loopback REST server. The first run pulls Alpine and Python images.

## Programs

| Program | What to check |
| --- | --- |
| [run_simplebox](01_getting_started/run_simplebox.blood) | One command changes directories. The next inherits the original directory. A pipeline sorts three lines. |
| [run_codebox](01_getting_started/run_codebox.blood) | Run guest Python from Blood, calculate Fibonacci numbers, summarize transactions and inspect the guest environment. |
| [copy_files](02_features/copy_files.blood) | Transfer a directory, rename a file in the guest and verify a round trip. |
| [set_cmd_and_user](02_features/set_cmd_and_user.blood) | Set the entrypoint and arguments, then run as UID 1000 and as nobody. |
| [run_commands](08_rest_api/run_commands.blood) | Read separate REST output streams and exit code 42, then pass a command environment variable. |
| [configure_boxes](08_rest_api/configure_boxes.blood) | Compare the server's CPU and memory settings with the requested values and check the working directory. |
| [rest_copy_files](08_rest_api/copy_files.blood) | Upload a directory and a single file through REST, then check the guest contents. |

## Run one example

Build the [native libraries and export their paths](../../sdks/blood/README.md#1-build-the-native-libraries). From the repository root, use the program name as the middle part of the entry point.

```sh
out=$(mktemp -d)
blood build examples.run_simplebox.main -o "$out/run_simplebox"
"$out/run_simplebox"
```

For a REST example, set `BOXLITE_REST_URL` to your trusted server and supply `BOXLITE_REST_API_KEY` if it requires authentication. The server must support synchronous execution. Each program creates and stops a real Box.

Set `BOXLITE_EXAMPLE_NETWORK=1` to include the optional package installation and GitHub Zen request in `run_codebox`. The example uses Blood on the host and Python inside the guest.
