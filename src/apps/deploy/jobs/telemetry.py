"""Synthetic OTLP traffic for the private endpoint. Retain trace ID for readback."""
from http.client import HTTPConnection
import json
import secrets
import time
from urllib.parse import urlsplit


def probe(endpoint, env, image):
    from release import private_link
    dest = urlsplit(endpoint)
    trace = secrets.token_hex(16)
    span = secrets.token_hex(8)
    end = time.time_ns()
    resource = {"attributes": [{"key": key, "value": {"stringValue": value}} for key, value in (
        ("service.name", "cp-release"), ("service.version", image),
        ("deployment.environment.name", env))]}
    scope = {"name": "cp.release"}
    log = dict(timeUnixNano=str(end), severityText="INFO", traceId=trace, spanId=span,
               body=dict(stringValue="Collector rollout probe"))
    metric = dict(name="cp.release.probe", gauge=dict(dataPoints=[dict(timeUnixNano=str(end), asInt="1")]))
    operation = dict(name="cp.release.check", traceId=trace, spanId=span, kind=1,
                     startTimeUnixNano=str(end - 1_000_000), endTimeUnixNano=str(end))
    for signal, item, data, rejected in [
        ("Logs", "logRecords", log, "rejectedLogRecords"),
        ("Traces", "spans", operation, "rejectedSpans"),
        ("Metrics", "metrics", metric, "rejectedDataPoints"),
    ]:
        category = "Spans" if signal == "Traces" else signal
        payload = {"resource" + category: [
            {"resource": resource, "scope" + category: [{"scope": scope, item: [data]}]}]}
        conn = HTTPConnection(dest.hostname, dest.port, timeout=10)
        try:
            if private_link.active():
                conn.sock = private_link.connect(dest.hostname, dest.port)
            conn.request("POST", "/v1/" + signal.lower(), body=json.dumps(payload),
                         headers={"Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 200:
                raise RuntimeError("OTLP probe failed")
            partial = json.loads(response.read(8192)).get("partialSuccess", {})
            if int(partial.get(rejected, 0)) or partial.get("errorMessage"):
                raise RuntimeError("OTLP probe partially rejected")
        finally:
            conn.close()
    return {"trace_id": trace, "accepted": ["logs", "traces", "metrics"]}
