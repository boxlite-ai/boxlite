"""Per-component resources. Pulumi owns private load balancers, identities and Lease."""
import hashlib
import json
from pathlib import Path
import re

DEPLOY = Path(__file__).resolve().parents[1]
PORT = {"api": 8443, "autoscaler": 8081, "envoy": 6379, "otel-collector": 4318, "hyperdx": 8080}
API_SETTINGS = ("CP_DATABASE_URL", "CP_COMMERCE_PUBLIC_URL", "CP_COMMERCE_INTERNAL_URL",
                "CP_COMMERCE_TOKEN", "CP_RUNNER_RPC_PORT", "CP_LEDGER_EPOCH", "CP_CPU_BPS",
                "CP_MEMORY_BPS", "CP_REQUIRED_CAPABILITIES")
API_TLS = ("tls.crt", "tls.key", "rpc-ca.crt", "rpc.crt", "rpc.key")
FILES = {
    "api": Path(__file__),
    "autoscaler": Path(__file__),
    "envoy": DEPLOY / "envoy/config.json",
    "otel-collector": DEPLOY / "observability/collector.yaml",
    "hyperdx": DEPLOY / "observability/hyperdx.json",
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def replicas(value):
    if type(value) is not int or not 1 <= value <= 10000:
        raise ValueError("invalid replica count")
    return value


def secret(name, key, field):
    return {"name": name, "valueFrom": {"secretKeyRef": {"name": key, "key": field}}}


def mock_metadata(pod, container):
    """One disposable MongoDB per mock HyperDX Pod. No service or shared volume."""
    import os
    from infra import isolation
    from release import candidate

    image = candidate.match("us-east5-docker[.]pkg[.]dev/" + isolation.PROJECT
                            + "/ultra-mock-[a-z0-9-]+/hyperdx-meta@sha256:" + candidate.HASH,
                            os.environ["CP_HYPERDX_METADATA_IMAGE"])
    pod.update(automountServiceAccountToken=False, securityContext=dict(fsGroup=999))
    pod.setdefault("volumes", []).append(dict(name="metadata", emptyDir={"sizeLimit": "1Gi"}))
    pod["volumes"].append(dict(name="metadata-tmp", emptyDir={"sizeLimit": "32Mi"}))
    pod["containers"].append(dict(
        name="metadata", image=image, env=[dict(name="HOME", value="/tmp")],
        command=["mongod", "--bind_ip", "127.0.0.1", "--nounixsocket", "--dbpath", "/data/db",
                 "--wiredTigerCacheSizeGB", "0.25"],
        securityContext=dict(runAsNonRoot=True, runAsUser=999, allowPrivilegeEscalation=False,
                             readOnlyRootFilesystem=True, capabilities={"drop": ["ALL"]}),
        resources={"requests": {"cpu": "100m", "memory": "512Mi"}},
        volumeMounts=[dict(name="metadata", mountPath="/data/db"), dict(name="metadata-tmp", mountPath="/tmp")],
        readinessProbe={"exec": {"command": ["mongosh", "--host", "127.0.0.1", "--norc", "--quiet",
                                              "--eval",
                                              "if(db.adminCommand({ping:1}).ok!==1)quit(1)"]},
                        "periodSeconds": 15, "timeoutSeconds": 5}))
    container["env"].append(dict(name="MONGO_URI", value="mongodb://127.0.0.1:27017/ultra"))


def resources(request, manifest, stacks):
    component = request["component"]
    opts = request.get("options", {})
    env = request["environment"]
    ns = "ultra" if env == "ultra" else "cp-" + env
    mock = "mock_environment" in manifest
    if "native_delivery" in opts and (mock or env != "ultra" or component != "autoscaler"
                                      or opts["native_delivery"] != "mac"):
        raise ValueError("native delivery requires the ultra Autoscaler")
    if mock and (env != "ultra" or manifest["mock_environment"] != env):
        raise ValueError("mock services are restricted to ultra")
    image = manifest["images"][component]
    if not re.fullmatch(r"[a-z0-9./:_-]+@sha256:[0-9a-f]{64}", image):
        raise ValueError("image must be pinned to an immutable digest")
    raw = FILES[component].read_bytes()
    if digest(raw) != manifest["configs"][component]:
        raise ValueError("configuration changed since build")
    labels = {"app": component, "boxlite-pool": "next"}
    if env == "ultra":
        labels["boxlite-stage"] = env
        if component in {"api", "autoscaler"} or (component == "hyperdx" and not mock):
            labels["boxlite-channel"] = "mock" if mock else "release"
    account = "autoscaler-next" if component == "autoscaler" else component
    docs = []

    def resource(kind, name, version="v1", **fields):
        obj = {"apiVersion": version, "kind": kind,
               "metadata": {"name": name, "namespace": ns, "labels": labels}, **fields}
        docs.append(obj)
        return obj

    def config(filename, data):
        name = f"{component}-{digest(data.encode())[:20]}"
        resource("ConfigMap", name, immutable=True, data={filename: data})
        return name

    port = PORT[component]
    service = dict(selector=labels, ports=[dict(name="app", port=port, targetPort=port)])
    resource("Service", account, spec=service)
    cpu, ram = str(opts.get("cpu", "500m")), str(opts.get("memory", "1024Mi"))
    if not re.fullmatch(r"[1-9]\d*m?", cpu) or not re.fullmatch(r"[1-9]\d*(Mi|Gi)", ram):
        raise ValueError("invalid pod resources")
    container = dict(name=component, image=image, ports=[dict(containerPort=port)],
                     resources={"requests": {"cpu": cpu, "memory": ram}},
                     securityContext={"allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}})
    pod = dict(serviceAccountName=account, terminationGracePeriodSeconds=60, containers=[container],
               topologySpreadConstraints=[dict(maxSkew=1, topologyKey="topology.kubernetes.io/zone",
                                               whenUnsatisfiable="ScheduleAnyway",
                                               labelSelector={"matchLabels": labels})])
    count = 2
    mount = None
    ready = live = {"tcpSocket": {"port": port}}
    if component in {"api", "autoscaler"}:
        secret_name = ("ultra-mock-" if mock else "ultra-" if env == "ultra" else "cp-") + component
        container["env"] = [
            {"name": "CP_ENV", "value": env},
            {"name": "POD_UID", "valueFrom": {"fieldRef": {"fieldPath": "metadata.uid"}}},
            {"name": "CP_VALKEY_URL", "value": f"redis://envoy.{ns}.svc:6379"},
            {"name": "OTEL_EXPORTER_OTLP_ENDPOINT", "value": f"http://otel-collector.{ns}.svc:4318"},
        ]
        if component == "api" and env == "ultra" and not mock:
            # Required key references keep a partial Secret from starting a rollout
            # with missing settings, without granting the publisher Secret reads.
            container["env"].extend(secret(key, secret_name, key) for key in API_SETTINGS)
        else:
            container["envFrom"] = [{"secretRef": {"name": secret_name}}]
        if env == "ultra":
            from release.candidate import ULTRA_PROJECT
            if not ULTRA_PROJECT or stacks["gke"]["project"] != ULTRA_PROJECT:
                raise ValueError("unexpected ultra project")
            container["env"].append({"name": "CP_ULTRA_PROJECT", "value": ULTRA_PROJECT})
        ready = {"httpGet": {"port": 8080, "path": "/ready"}}
        live = {"httpGet": {"port": 8080, "path": "/live"}}
        if component == "autoscaler":
            if opts.get("native_delivery") == "mac":
                container["env"].append(dict(name="CP_ULTRA_NATIVE_DELIVERY", value="mac"))
            resource("Service", "autoscaler-peers", spec=dict(service, clusterIP="None"))
            container["env"] += [
                {"name": "CP_SCALER_CONFIG", "value": "/etc/boxlite/pool.json"},
                {"name": "CP_SCALER_PEERS", "value": f"autoscaler-peers.{ns}.svc"},
            ]
            mount = "ultra-pool" if env == "ultra" else "cp-pool"
        else:
            if not mock:
                cluster = stacks["gke"]
                container["env"] += [
                    {"name": "CP_GCP_PROJECT", "value": cluster["project"]},
                    {"name": "CP_REGION", "value": cluster["region"]},
                ]
                if env == "ultra":
                    dispatch = cluster.get("native_dispatch_port")
                    if type(dispatch) is not int or not 1024 <= dispatch <= 65535 or dispatch in (8080, port):
                        raise ValueError("native API needs the GKE private dispatch port")
                    container["ports"].append({"name": "dispatch", "containerPort": dispatch})
                    container["env"].append({"name": "CP_NATIVE_DISPATCH_PORT", "value": str(dispatch)})
            policy = opts.get("hpa")
            if env == "ultra" and not mock and "replicas" not in opts and "hpa" not in opts:
                policy = {"min": 3, "max": 4}
            if policy is not None:
                low, high = replicas(policy["min"]), replicas(policy["max"])
                if high < low:
                    raise ValueError("invalid HPA interval")
                count = None
                resource("HorizontalPodAutoscaler", "api", "autoscaling/v2", spec={
                    "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "api"},
                    "minReplicas": low, "maxReplicas": high, "metrics": [
                        {"type": "Resource", "resource": {"name": "cpu", "target":
                            {"type": "Utilization", "averageUtilization": 80}}}]})
            else:
                count = replicas(opts.get("replicas", 2))
            pod["volumes"] = [{"name": "tls", "secret": {"secretName": "ultra-api-tls" if env == "ultra" else "cp-api-tls"}}]
            if env == "ultra" and not mock:
                tls = pod["volumes"][0]["secret"]
                tls.update(items=[dict(key=key, path=key) for key in API_TLS], defaultMode=0o440)
                pod["securityContext"] = dict(fsGroup=65532, runAsNonRoot=True, runAsUser=65532)
            container["volumeMounts"] = [{"name": "tls", "mountPath": "/etc/boxlite/tls", "readOnly": True}]
    elif component == "envoy":
        count = replicas(opts.get("replicas", 2))
        settings = json.loads(raw)
        address = settings["static_resources"]["clusters"][0]["load_assignment"]["endpoints"][0]
        seed = address["lb_endpoints"][0]["endpoint"]["address"]["socket_address"]
        host, upstream = stacks["valkey"]["valkey_host"], stacks["valkey"]["valkey_port"]
        if not host or type(upstream) is not int or not 1 <= upstream <= 65535:
            raise ValueError("invalid Valkey seed")
        if mock:
            from infra import rehearsal
            if rehearsal.enabled.get():
                from release.private_link import probe_image
                pod["automountServiceAccountToken"] = False
                pod["containers"].append(dict(
                    name="cache-probe", image=probe_image(), command=["sleep", "infinity"],
                    securityContext={"allowPrivilegeEscalation": False, "runAsNonRoot": True,
                                     "runAsUser": 65532, "readOnlyRootFilesystem": True,
                                     "capabilities": {"drop": ["ALL"]}},
                    resources={"requests": {"cpu": "10m", "memory": "16Mi"}}))
        seed.update(address=host, port_value=upstream)
        mount = config("envoy.json", json.dumps(settings, sort_keys=True))
        args = ["-c", "/etc/boxlite/envoy.json"]
        # The image entrypoint tries to chown the log devices as root. Run
        # Envoy itself with the same dropped capabilities during validation
        # and serving so a successful dry run exercises the real entrypoint.
        container["command"] = ["envoy"]
        container["securityContext"].update(runAsUser=65532, runAsNonRoot=True)
        container["args"] = [*args, "--drain-time-s", "30"]
        pod["initContainers"] = [dict(name="validate", image=image, command=container["command"],
                                      securityContext=container["securityContext"],
                                      args=[*args, "--mode", "validate"])]
    else:
        ch = f"clickhouse.{ns}.svc.cluster.local"
        container["env"] = [secret("CLICKHOUSE_USERNAME", "cp-clickhouse", "username"),
                            secret("CLICKHOUSE_PASSWORD", "cp-clickhouse", "password")]
        if component == "otel-collector":
            mount = config("collector.yaml", raw.decode())
            container["args"] = ["--config=/etc/boxlite/collector.yaml"]
            days = stacks["observability"]["retention_days"]
            if type(days) is not int or not 1 <= days <= 3650:
                raise ValueError("invalid telemetry retention interval")
            container["env"] += [
                {"name": "CLICKHOUSE_ENDPOINT", "value": f"tcp://{ch}:9000"},
                {"name": "CLICKHOUSE_TTL", "value": f"{days * 24}h"},
            ]
            ready = live = {"httpGet": {"port": 13133, "path": "/"}}
        else:
            count = 1
            values = json.loads(raw)
            native = env == "ultra" and not mock
            if native:
                pod["automountServiceAccountToken"] = False
                container["env"].extend(secret(key, "cp-hyperdx", key) for key in
                                        ("MONGO_URI", "EXPRESS_SESSION_SECRET", "TOKEN_ENCRYPTION_KEY"))
                metrics = {"name": "Control plane metrics", "connection": "BoxLite", "kind": "metric",
                           "from": {"databaseName": "otel", "tableName": ""},
                           "timestampValueExpression": "TimeUnix",
                           "resourceAttributesExpression": "ResourceAttributes",
                           "logSourceId": "Control plane logs",
                           "metricTables": {kind: "otel_metrics_" + kind.replace(" ", "_") for kind in
                                            ("gauge", "histogram", "sum", "summary", "exponential histogram")}}
                for source in values["DEFAULT_SOURCES"]:
                    source["metricSourceId"] = metrics["name"]
                values["DEFAULT_SOURCES"].append(metrics)
            else:
                container["envFrom"] = [{"secretRef": {"name": "cp-hyperdx"}}]
            name = config("settings.json", json.dumps(values) if native else raw.decode())
            values["DEFAULT_SOURCES"] = json.dumps(values["DEFAULT_SOURCES"])
            # Kubernetes expands references to earlier entries inside "value".
            # The generated credentials use only alphanumeric characters.
            values["DEFAULT_CONNECTIONS"] = json.dumps([dict(name="BoxLite", host=f"http://{ch}:8123",
                                                       username="$(CLICKHOUSE_USERNAME)", password="$(CLICKHOUSE_PASSWORD)")])
            values["OTEL_EXPORTER_OTLP_ENDPOINT"] = f"http://otel-collector.{ns}.svc:4318"
            container["env"] += [{"name": key, "value": value} for key, value in values.items()]
            mount = name
            # Check the query path from inside the HyperDX Pod. Neither
            # credentials nor query output cross the management interface.
            query = """
const [db] = JSON.parse(process.env.DEFAULT_CONNECTIONS);
const headers = {"X-ClickHouse-User": db.username, "X-ClickHouse-Key": db.password};
const checks = [fetch("http://127.0.0.1:8080/"),
    fetch(db.host, {method: "POST", headers, body: "SELECT 1 FROM otel.otel_logs LIMIT 1"})];
"""
            if native:
                query += 'checks.push(fetch("http://127.0.0.1:8000/health"));'
                query += """
const metrics = JSON.parse(process.env.DEFAULT_SOURCES).find(s => s.kind === "metric");
const names = Object.values(metrics.metricTables).map(name => "'" + name + "'").join(",");
checks.push(fetch(db.host, {method: "POST", headers, body:
  "SELECT count() FROM system.tables WHERE database='otel' AND name IN (" + names + ")"})
  .then(async r => ({ok: r.ok && Number(await r.text()) === 5})));
"""
            if mock:
                from infra import rehearsal
                if rehearsal.enabled.get():
                    mock_metadata(pod, container)
                    query += 'checks.push(fetch("http://127.0.0.1:8000/health"));'
            query += """
Promise.all(checks)
  .then(results => process.exit(results.every(r => r.ok) ? 0 : 1))
  .catch(() => process.exit(1));
"""
            ready = {"exec": {"command": ["node", "-e", query]}, "timeoutSeconds": 4}
    if mount:
        pod.setdefault("volumes", []).append({"name": "config", "configMap": {"name": mount}})
        container["volumeMounts"] = [{"name": "config", "mountPath": "/etc/boxlite", "readOnly": True}]
        for init in pod.get("initContainers", []):
            init["volumeMounts"] = container["volumeMounts"]
    if env == "ultra" and component == "autoscaler":
        container["env"] += [
            {"name": "CP_WORKLOAD_ACCOUNT", "valueFrom": {"fieldRef": {"fieldPath": "spec.serviceAccountName"}}},
            {"name": "CP_RELEASE_CHANNEL", "value": "mock" if mock else "release"},
        ]
        if not mock:
            # The same private CA verifies the authenticated API from the
            # controller and the management host. Mount only the public CA.
            pod["volumes"].append({"name": "api-ca", "secret": {"secretName": "ultra-api-ca",
                                     "items": [{"key": "ca.crt", "path": "ca.crt"}]}})
            container["volumeMounts"].append({"name": "api-ca", "mountPath": "/etc/boxlite/ultra", "readOnly": True})
            container["env"].append({"name": "CP_API_CA_FILE", "value": "/etc/boxlite/ultra/ca.crt"})
            if "runner_issuer" in stacks["gke"]:
                if stacks["gke"]["runner_issuer"] != "https://autoscaler.ultra.internal:8443":
                    raise ValueError("unexpected issuer endpoint")
                container["env"].append({"name": "CP_RUNNER_ISSUER", "value": "1"})
                container["ports"].append({"name": "issuer", "containerPort": 8443})
                pod["securityContext"] = dict(fsGroup=65532, runAsNonRoot=True, runAsUser=65532)
                for name, source, keys in (
                        ("issuer", "ultra-runner-issuer", ("issuer.crt", "issuer.key", "rpc-ca.crt")),
                        ("issuer-tls", "ultra-autoscaler-tls", ("tls.crt", "tls.key"))):
                    pod["volumes"].append(dict(name=name, secret=dict(secretName=source, defaultMode=0o440,
                                                   items=[dict(key=k, path=k) for k in keys])))
                    container["volumeMounts"].append(dict(name=name, mountPath="/etc/boxlite/" + name,
                                                          readOnly=True))
    if mock and component == "autoscaler":
        from infra import rehearsal
        if rehearsal.enabled.get():
            container["env"].append({"name": "CP_ULTRA_MAC_DELIVERY", "value": "1"})
        pod["volumes"].append({"name": "ca", "secret": {"secretName": "ultra-api-ca"}})
        container["volumeMounts"].append({"name": "ca", "mountPath": "/etc/boxlite/ultra", "readOnly": True})
        container["env"].append({"name": "CP_API_CA_FILE", "value": "/etc/boxlite/ultra/ca.crt"})
    if component == "api" and not mock and stacks["gke"].get("mock_commerce") is True:
        from commerce.workload import attach
        docs.append(attach(pod, container, image))
    if mock and component == "api":
        if count != 1 or opts.get("hpa"):
            raise ValueError("mock API uses one replica, set replicas to 1")
        # Keep the mock server on loopback. The external listener always uses TLS.
        route = config("proxy.json", json.dumps(mock_proxy(), sort_keys=True))
        pod["volumes"].extend([{"name": "proxy", "configMap": {"name": route}},
                               {"name": "pool", "configMap": {"name": "ultra-pool"}}])
        pod["containers"].append(dict(name="tls", image=manifest["images"]["envoy"],
                                      args=["-c", "/proxy/proxy.json"],
                                      volumeMounts=container.pop("volumeMounts") +
                                      [{"name": "proxy", "mountPath": "/proxy", "readOnly": True}]))
        container["volumeMounts"] = [{"name": "pool", "mountPath": "/etc/boxlite", "readOnly": True}]
        container["env"] += [
            {"name": "CP_MOCK_ENV", "value": "ultra"},
            {"name": "CP_REGION", "value": stacks["gke"]["region"]},
            {"name": "CP_MOCK_BIND", "value": "127.0.0.1:18080"},
            {"name": "CP_SCALER_CONFIG", "value": "/etc/boxlite/pool.json"},
        ]
        live = {"httpGet": {"port": 8080, "path": "/health"}}
    container["startupProbe"] = dict(live, periodSeconds=5, failureThreshold=60)
    container["readinessProbe"] = dict(ready, periodSeconds=5, failureThreshold=2)
    container["livenessProbe"] = dict(live, periodSeconds=10, failureThreshold=3)
    surge = "25%" if component == "api" else 1
    spec = dict(selector={"matchLabels": labels},
                strategy={"type": "RollingUpdate", "rollingUpdate": {"maxUnavailable": 0, "maxSurge": surge}},
                template={"metadata": {"labels": labels, "annotations": {"boxlite/config": digest(raw)}},
                          "spec": pod})
    if mock and component == "api":
        spec["strategy"] = {"type": "Recreate"}
    if count is not None:
        spec["replicas"] = count
    resource("Deployment", account, "apps/v1", spec=spec)
    return docs


def mock_proxy():
    def socket(address, port):
        return {"socket_address": {"address": address, "port_value": port}}

    def listener(port, tls):
        matches = [{"prefix": "/"}] if tls else [{"path": p} for p in ("/ready", "/health", "/config-version")]
        routes = [dict(match=m, route={"cluster": "api"}) for m in matches]
        router = {"name": "envoy.filters.http.router", "typed_config": {
            "@type": "type.googleapis.com/envoy.extensions.filters.http.router.v3.Router"}}
        chain = {"filters": [{"name": "envoy.filters.network.http_connection_manager", "typed_config": {
            "@type": "type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager",
            "stat_prefix": "mock", "http_filters": [router], "route_config": {
                "virtual_hosts": [{"name": "mock", "domains": ["*"], "routes": routes}]}}}]}
        if tls:
            cert = {"certificate_chain": {"filename": "/etc/boxlite/tls/tls.crt"},
                    "private_key": {"filename": "/etc/boxlite/tls/tls.key"}}
            chain["transport_socket"] = {"name": "envoy.transport_sockets.tls", "typed_config": {
                "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext",
                "common_tls_context": {"tls_certificates": [cert]}}}
        return dict(name=str(port), address=socket("0.0.0.0", port), filter_chains=[chain])

    address = socket("127.0.0.1", 18080)
    assignment = dict(cluster_name="api", endpoints=[{"lb_endpoints": [{"endpoint": {"address": address}}]}])
    cluster = dict(name="api", connect_timeout="2s", type="STATIC", load_assignment=assignment)
    return {"static_resources": {"listeners": [listener(8443, True), listener(8080, False)], "clusters": [cluster]}}
