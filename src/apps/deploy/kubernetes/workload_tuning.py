"""Per-process overrides for the native ultra API, bound to the release plan."""
import re

LIMITS = {
    "TOKIO_WORKER_THREADS": 32,
    "CP_API_PG_MIN_CONNECTIONS": 8,
    "CP_API_PG_MAX_CONNECTIONS": 16,
    "CP_API_VALKEY_CONNECTIONS": 4,
    "CP_API_VALKEY_PIPELINES_PER_CONNECTION": 32,
}


def validate(values):
    if not isinstance(values, dict) or set(values) - LIMITS.keys():
        raise ValueError("unknown API runtime setting")
    for key, value in values.items():
        if type(value) is not int or not 1 <= value <= LIMITS[key]:
            raise ValueError(f"invalid {key}")
    if values.get("CP_API_PG_MIN_CONNECTIONS", 8) > values.get("CP_API_PG_MAX_CONNECTIONS", 16):
        raise ValueError("API database minimum exceeds maximum")
    return values


def observed(container):
    values = {}
    for entry in container.get("env", []):
        key = entry["name"]
        if key in LIMITS:
            raw = entry.get("value")
            if (key in values or "valueFrom" in entry or not isinstance(raw, str)
                    or not re.fullmatch("[1-9][0-9]?", raw)):
                raise ValueError("unconfirmed API runtime setting")
            values[key] = int(raw)
    return validate(values)


def replace(container, values):
    observed(container)
    env = [e for e in container["env"] if e["name"] not in LIMITS]
    validate(values)
    env.extend(dict(name=k, value=str(values[k])) for k in LIMITS if k in values)
    return env


def configure(request, manifest, deployment):
    options = request.get("options", {})
    if "api_runtime" not in options:
        return
    if (request["environment"] != "ultra" or request["component"] != "api"
            or "mock_environment" in manifest):
        raise ValueError("runtime settings require the native ultra API")
    api, = (c for c in deployment["spec"]["template"]["spec"]["containers"] if c["name"] == "api")
    if observed(api):
        raise ValueError("conflicting API runtime settings")
    api["env"] = replace(api, options["api_runtime"])
