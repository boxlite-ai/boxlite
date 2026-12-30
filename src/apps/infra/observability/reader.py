"""Opt-in HTTPS and a restricted ClickHouse profile for the ultra operator."""
import hashlib
from ipaddress import IPv4Address, IPv4Network
import re

TABLES = ("otel_logs", "otel_traces", "otel_metrics_gauge", "otel_metrics_histogram",
          "otel_metrics_exponential_histogram", "otel_metrics_sum", "otel_metrics_summary")
SERVER = """<clickhouse>
  <https_port>8443</https_port>
  <openSSL><server>
    <certificateFile>/etc/boxlite-ck/tls.crt</certificateFile>
    <privateKeyFile>/etc/boxlite-ck/tls.key</privateKeyFile>
    <verificationMode>none</verificationMode>
    <disableProtocols>sslv2,sslv3,tlsv1,tlsv1_1</disableProtocols>
  </server></openSSL>
</clickhouse>"""


def users(password, source):
    source = IPv4Address(source)
    if not re.fullmatch("[0-9a-f]{64}", password):
        raise ValueError("expected a fresh reader credential")
    digest = hashlib.sha256(password.encode()).hexdigest()
    grants = "".join(f"<query>GRANT SELECT ON otel.{table}</query>" for table in TABLES)
    return f"""<clickhouse>
  <profiles><cpctrl_reader>
    <readonly>1</readonly>
    <allow_ddl>0</allow_ddl>
    <allow_introspection_functions>0</allow_introspection_functions>
    <max_execution_time>10</max_execution_time>
    <max_threads>2</max_threads>
    <max_memory_usage>268435456</max_memory_usage>
    <max_concurrent_queries_for_user>2</max_concurrent_queries_for_user>
    <max_rows_to_read>10000000</max_rows_to_read>
    <max_bytes_to_read>536870912</max_bytes_to_read>
    <max_result_rows>5000</max_result_rows>
    <max_result_bytes>2097152</max_result_bytes>
    <result_overflow_mode>throw</result_overflow_mode>
    <log_queries>0</log_queries>
    <log_query_threads>0</log_query_threads>
  </cpctrl_reader></profiles>
  <users><cpctrl_reader>
    <password_sha256_hex>{digest}</password_sha256_hex>
    <networks><ip>{source}/32</ip></networks>
    <profile>cpctrl_reader</profile>
    <grants>{grants}</grants>
  </cpctrl_reader></users>
</clickhouse>"""


def management_cidr(source, cidr):
    ip = IPv4Address(source)
    if not ip.is_private or ip not in IPv4Network(cidr):
        raise ValueError("reader requires the management host in ultra")
    return f"{ip}/32"


def attach(ingress, mounts, volumes, secret, management):
    if not re.fullmatch("ultra-ck-reader-[a-f0-9]{16}", secret):
        raise ValueError("dedicated reader secret required")
    ingress.append({"from": [{"ipBlock": {"cidr": management}}],
                    "ports": [{"protocol": "TCP", "port": 8443}]})
    volumes.append({"name": "ck-reader", "secret": {"secretName": secret}})
    for key, path in (("server.xml", "/etc/clickhouse-server/config.d/ck-reader.xml"),
                      ("users.xml", "/etc/clickhouse-server/users.d/ck-reader.xml"),
                      ("tls.crt", "/etc/boxlite-ck/tls.crt"), ("tls.key", "/etc/boxlite-ck/tls.key")):
        mounts.append(dict(name="ck-reader", mountPath=path, subPath=key, readOnly=True))
