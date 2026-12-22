"""Generate a Compose project without bind mounts or fixed host ports."""

from pathlib import Path
import platform

HERE = Path(__file__).resolve().parent
IMAGES = {
    "clickhouse": "clickhouse/clickhouse-server:25.8.4.13",
    "db": "postgres:16.9-alpine",
    "valkey": "valkey/valkey:9.1.0",
    "redis": "redis:8.2.1-alpine",
    "proxy": "envoyproxy/envoy:v1.35.3",
    "collector": "otel/opentelemetry-collector-contrib:0.132.2",
    "pubsub": "gcr.io/google.com/cloudsdktool/google-cloud-cli@sha256:ddf9865dc8322104d50cf7b59988ca53c08c0953cee082d0536f35df51a90d38",
}
GROUPS = {
    "all": {"db", "valkey", "redis", "collector", "pubsub", "clickhouse"},
    "api": {"db", "valkey", "pubsub", "clickhouse"},
    "clickhouse": {"clickhouse"},
    "runner": {"valkey", "pubsub"},
    "autoscaler": {"db", "valkey"},
    "telemetry": {"collector"},
    "database": {"db"},
    "valkey": {"valkey", "redis"},
    "pubsub": {"pubsub"},
}


def service(kind, port, **kwargs):
    return dict(image=IMAGES[kind], ports=[f"127.0.0.1::{port}"], **kwargs)


def compose_spec(group, password, sink_port, seeds):
    components = GROUPS[group]
    services = {}
    if "clickhouse" in components:
        services["clickhouse"] = service("clickhouse", 8123, environment={
            "CLICKHOUSE_USER": "cp_test", "CLICKHOUSE_PASSWORD": password,
            "CLICKHOUSE_DB": "otel",
        }, healthcheck={"test": ["CMD", "wget", "-qO-", "http://127.0.0.1:8123/ping"],
                         "interval": "2s", "timeout": "2s", "retries": 40})
        config = (HERE.parent / "crates/common/examples/clickhouse.yaml").read_text()
        services["otel-db"] = service(
            "collector", 4318,
            command=["--config=env:CP_LOCAL_CONFIG"],
            depends_on={"clickhouse": {"condition": "service_healthy"}},
            environment={
                "CP_LOCAL_CONFIG": config.replace("$", "$$"),
                "CLICKHOUSE_ENDPOINT": "tcp://clickhouse:9000",
                "CLICKHOUSE_DATABASE": "otel", "CLICKHOUSE_USERNAME": "cp_test",
                "CLICKHOUSE_PASSWORD": password,
            },
        )
    if "db" in components:
        services["db"] = service("db", 5432, environment={
            "POSTGRES_USER": "cp", "POSTGRES_DB": "cp", "POSTGRES_PASSWORD": password,
        })
    for backend in sorted(components & {"valkey", "redis"}):
        for index in range(3):
            services[f"{backend}-{index}"] = {
                "image": IMAGES[backend],
                "command": [
                    f"{backend}-server", "--cluster-enabled", "yes",
                    "--cluster-node-timeout", "5000", "--appendonly", "no",
                    "--save", "", "--protected-mode", "no",
                ],
            }
        config = (HERE / "envoy.yaml").read_text().replace("SEED", seeds.get(backend, f"{backend}-0"))
        services[f"{backend}-proxy"] = service(
            "proxy", 6379, entrypoint=["envoy"],
            command=["--concurrency", "2", "--config-yaml", config],
        )
    if "pubsub" in components:
        services["pubsub"] = service(
            "pubsub", 8085,
            entrypoint=["gcloud", "beta", "emulators", "pubsub", "start"],
            command=["--project=cp-local", "--host-port=0.0.0.0:8085", "--quiet"],
            environment={"CLOUDSDK_CORE_DISABLE_USAGE_REPORTING": "true",
                         "CLOUDSDK_COMPONENT_MANAGER_DISABLE_UPDATE_CHECK": "true"},
        )
    if "collector" in components:
        collector_config = (HERE.parent / "crates/common/examples/collector.yaml").read_text()
        services["collector"] = service(
            "collector", 4318,
            command=["--config=env:CP_LOCAL_CONFIG"],
            environment={
                "CP_LOCAL_CONFIG": collector_config.replace("$", "$$"),
                "CP_OTLP_SINK_PORT": str(sink_port),
                "CP_OTLP_SINK_HOST": "host.docker.internal",
            },
        )
        if platform.system() == "Linux":
            services["collector"]["extra_hosts"] = ["host.docker.internal:host-gateway"]
    return {"services": services}
