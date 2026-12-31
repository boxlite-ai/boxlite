"""Generate a Compose project without bind mounts or fixed host ports."""

import os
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
}
GROUPS = {
    "capacity": {"db", "valkey"},
    "all": {"db", "valkey", "redis", "collector", "clickhouse"},
    "api": {"db", "valkey", "clickhouse"},
    "clickhouse": {"clickhouse"},
    "runner": {"valkey"},
    "autoscaler": {"db", "valkey"},
    "telemetry": {"collector"},
    "database": {"db"},
    "valkey": {"valkey", "redis"},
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
        # The initializer briefly answers localhost /ping before the server
        # exposes the native protocol to the Collector on the Compose network.
        }, healthcheck={"test": ["CMD", "clickhouse-client", "--host", "clickhouse", "--port", "9000",
                                 "--user", "cp_test", "--database", "otel", "--query", "SELECT 1"],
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
        if group == "capacity":
            services["db"].update(image="postgres:18.6", cpus=2, command=[
                "postgres", "-c", "max_connections=1000", "-c", "superuser_reserved_connections=30",
                "-c", "max_worker_processes=64", "-c", "max_parallel_workers=8",
                "-c", "max_parallel_workers_per_gather=2", "-c", "autovacuum_max_workers=3",
                "-c", "synchronous_commit=on",
            ])
    for backend in sorted(components & {"valkey", "redis"}):
        for index in range(4 if group == "capacity" else 3):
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
            command=["--concurrency", "4" if group == "capacity" else "2", "--config-yaml", config],
        )
        if group == "capacity":
            services["second-proxy"] = dict(services["valkey-proxy"])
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
        elif platform.system() == "Darwin" and os.getenv("CP_LOCAL_COLIMA") == "1":
            # The Colima user-mode network exposes macOS loopback via Lima's
            # gateway even when the guest resolver lacks Docker Desktop names.
            services["collector"]["extra_hosts"] = ["host.docker.internal:192.168.5.2"]
    return {"services": services}
