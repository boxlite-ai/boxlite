# Isolated control plane test peers

The three binaries in `cp-integration-tests` implement only the autoscaler and release test protocols. They have no cloud client, no public Box API and no workload execution path. CI builds them separately from the API and Runner. A mock retirement always reports incomplete inventory, missing credential revocation and an unretired Runner. It cannot supply proof for VM deletion.

## Local checks

Run these commands from the repository root with a fresh local component group. The test harness starts and reaps subprocesses on random loopback ports. Each test creates a token and a unique `mock-<UUID>` Valkey namespace. The cluster test runs the actual autoscaler source, policy engine and queue calculation.

```sh
make cp-build CRATE=cp-integration-tests CP_BUILD_ARGS='--bin mock-api --bin mock-runner --bin mock-workload'
make cp-test CRATE=cp-integration-tests CP_TEST_ARGS='--test mocks'
(
  set -e
  export CP_GROUP=runner
  export CP_RUN_DIR="$(mktemp -d)"
  trap 'make cp-local-down' EXIT
  make cp-local-up
  python3 -B src/apps/local/with_endpoints.py make cp-test CRATE=cp-integration-tests CP_TEST_ARGS='--test mocks -- --ignored'
)
```

## Test configuration

All processes require `CP_MOCK_ENV` set to `local` or `ultra`, and the same private `CP_MOCK_TOKEN` of at least 32 characters. If present, `CP_ENV` and `CP_ENVIRONMENT` must agree. Keep tokens out of logs and artifacts.

| Process | Settings |
| --- | --- |
| API | `CP_MOCK_BIND` must be loopback. The default is `127.0.0.1:8080`. `CP_MOCK_DIGESTS` lists allowed `sha256:<lowercase hex>` executable digests, comma-separated. `CP_MOCK_MANIFESTS` lists independently checked mock candidate SHA-256 values without the prefix. Omission blocks image verification. |
| API with cache | `CP_VALKEY_URL` and `POD_UID` (UUID). Local mode accepts only loopback Redis and requires a fresh `CP_MOCK_NAMESPACE=mock-<UUID>`. Ultra uses its dedicated Envoy endpoint, `CP_REGION`, and the mounted `CP_SCALER_CONFIG` pool file. |
| Clients | `CP_MOCK_API` must be an HTTP origin on `127.0.0.1` locally. Ultra requires `https://api.ultra.internal:8443` and a private CA PEM file at `CP_MOCK_CA`. Clients disable redirects and proxies. |
| Runner | `CP_MOCK_ID` is the numeric VM ID. `CP_MOCK_NAME` follows `ultra-next-<plan>-NNNN`. `CP_MOCK_ZONE` belongs to the configured region. `CP_MOCK_DISK` identifies the persistent filesystem. Synthetic capacity defaults to 8000 CPU milliunits, 4096 MiB RAM and 100 GiB disk. Override with `CP_MOCK_CPU_MILLI`, `CP_MOCK_MEM_MIB` and `CP_MOCK_DISK_GIB`. |

The Linux Runner hashes its running executable through `/proc/self/exe`. The local macOS fallback uses the executable path. `mock-runner --digest` prints this value. The compile-time `CP_MOCK_VERSION` string differentiates test releases. The Runner keeps retrying if the API is unavailable.

## Workload commands

```sh
mock-workload status
mock-workload load 17 80 10 5
mock-workload queue 10
mock-workload queue 0
mock-workload fault 17 isolated
mock-workload fault 17 none
```

Load arguments are CPU, memory and disk usage percentages. Heartbeats publish samples once per second. Queue demand accepts 0 through 256 entries with a 120 second deadline. A foreign queue member blocks replacement. Fault modes are `offline`, `no_ack`, `isolated`, `pending`, `reserved` and `none`.

Use one mock API replica behind the private TLS sidecar. Fence ownership survives Runner replacement while the API remains up. The API keeps test state in memory and refuses to take over a populated Runner directory. Start each new run with isolated empty test storage. Live image qualification, API failover, real workload reconciliation and irreversible deletion remain separate integration checks.
