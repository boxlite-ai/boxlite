# Native ultra HyperDX metadata

Only a native ultra release bucket enables the single MongoDB StatefulSet.
The mock channel keeps its disposable backend. Other environments retain
their existing Secret and storage arrangements.

The image in `Pulumi.ultra.yaml` is the Linux amd64 manifest of the official
MongoDB 8.0.40 image. Review a new digest before changing it. The following
read-only checks show the platform and version without pulling the layers.

```sh
image=$(awk '/cp:mongoImage:/ {print $2}' src/apps/infra/observability/Pulumi.ultra.yaml)
crane config "$image" | jq '{os,architecture,version:[.config.Env[] | select(startswith("MONGO_VERSION="))]}'
```

The stack provisions a zonal 10 GiB balanced disk, a retained PV and
a single-writer claim. Only native HyperDX Pods in ultra may connect.
MongoDB uses SCRAM over the private cluster network. This setup does not
provide TLS, HA or independent backups. The disk survives Pod replacement.
Destroying a disposable stack also removes its managed disk.

Use a private, authorized Kubernetes context after deployment. Check only
the Secret names and key names. Never print values or copy them into logs.

```sh
kubectl -n ultra get secret cp-hyperdx hyperdx-mongo -o 'go-template={{range .items}}{{.metadata.name}} {{range $key,$value := .data}}{{$key}} {{end}}{{"\n"}}{{end}}'
kubectl -n ultra get pvc hyperdx-mongo
kubectl -n ultra rollout status statefulset/hyperdx-mongo
kubectl -n ultra rollout status deployment/hyperdx
```

The MongoDB probe authenticates as the database-scoped application user.
Deploy the Collector before HyperDX. HyperDX readiness checks the UI, API,
log query and five metric tables. On first team setup, verify the linked
log, trace and metric sources. HyperDX does not overwrite existing sources.

Preserve both immutable Secrets and the encrypted Pulumi state with the disk.
The bootstrap script runs only on empty storage. If a credential or the
token encryption key is lost, stop and reconcile the original state before
restarting the stack. Generating replacement Secrets alone cannot recover it.
