"""Closed input contract for one redacted, offline pool observation."""
from datetime import datetime
import json
import re

from infra.run import DEPENDENCIES
from kubernetes.manifests import API_SETTINGS

LIMIT = 8 * 1024 * 1024
PHASES = ("scope", "bootstrap", "bound", "updated", "trial")
SHARDS = {f"{i:02}" for i in range(16)}
POOL_LISTS = ("approved", "compiled", "immutable", "active")
SCALER_LISTS = ("mounted", "loaded")
API = "identity config primary cache entitlement tls ports directory loaded".split()
SCALER = "identity config role primary cache tls ports mount loaded observe".split()
RUNNER = "identity certificate keyPair permissions host disk boot registration heartbeat capacity".split()
POOL = ("telemetry migration proxy directory source compiled immutable active projection "
        "slices inventory plans binding transition").split()
ROW_CHECKS = ("present", "valid", "same")
QUEUE_CHECKS = ("grant", "receipt", "physical", "total", "stable")


def require(ok):
    if not ok:
        raise ValueError("invalid evidence")


def distinct(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result)
        result[key] = value
    return result


def reject_number(_):
    raise ValueError("unexpected number")


def decode(stream):
    raw = stream.read(LIMIT + 1)
    require(len(raw) <= LIMIT)
    text = raw.decode("utf-8")
    # Bound nesting before the decoder allocates containers. Brackets inside
    # strings, including after escaped quotes, do not change the depth.
    depth = 0
    quoted = escaped = False
    for char in text:
        if escaped:
            escaped = False
        elif quoted and char == "\\":
            escaped = True
        elif char == '"':
            quoted = not quoted
        elif not quoted and char in "[{":
            depth += 1
            require(depth <= 8)
        elif not quoted and char in "]}":
            depth -= 1
    return json.loads(text, object_pairs_hook=distinct, parse_constant=reject_number,
                      parse_int=reject_number, parse_float=reject_number)


def fields(obj, names):
    require(type(obj) is dict and obj.keys() == set(names.split()))


def identifier(value):
    require(isinstance(value, str) and re.fullmatch("[A-Za-z][A-Za-z0-9]{0,63}", value))


def timestamp(value):
    require(re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", value))
    datetime.fromisoformat(value[:-1])


def array(values):
    require(type(values) is list)
    return values


def index(values, *keys):
    result = {}
    for item in array(values):
        key = item[keys[0]] if len(keys) == 1 else tuple(item[k] for k in keys)
        require(key not in result)
        result[key] = item
    return result


def modules(values):
    require(len(set(array(values))) == len(values) and set(values) <= DEPENDENCIES.keys())


def coverage(item, binding=False):
    identifier(item["source"])
    level = item["coverage"]
    require(level in ("complete", "partial", "unknown"))
    names = "source coverage"
    if binding:
        identifier(item["object"])
        names += " object"
    if level == "unknown":
        fields(item, names)
    elif not binding:
        fields(item, names + " slices")
        # Only this field permits arbitrary strings. All others, including
        # object keys, use shorter closed vocabularies, timestamps or IDs.
        for value in array(item["slices"]):
            require(isinstance(value, str) and len(value.encode("utf-8")) <= 128)
    else:
        if level == "complete" or "hasEnvFrom" in item:
            require(type(item["hasEnvFrom"]) is bool)
            names += " hasEnvFrom"
        fields(item, names + " entries")
        allowed = (*API_SETTINGS, "OTHER")
        for entry in array(item["entries"]):
            fields(entry, "name kind secret key required")
            require(entry["name"] in allowed)
            if entry["kind"] == "secretKeyRef":
                require(entry["secret"] in ("ultra-api", "OTHER") and entry["key"] in allowed
                        and type(entry["required"]) is bool)
            else:
                require(entry["kind"] in ("literal", "other", "conflict")
                        and all(entry[k] is None for k in ("key", "secret", "required")))


def rows(values, keys=None):
    checks = ROW_CHECKS if keys else QUEUE_CHECKS
    for row in array(values):
        fields(row, "object approved observed " + ("key " if keys else "version shard ") + " ".join(checks))
        for name in ("object", "approved", "observed"):
            identifier(row[name])
        require(all(row[k] is None or type(row[k]) is bool for k in checks))
        if keys:
            require(row["key"] in keys)
        else:
            identifier(row["version"])
            require(row["shard"] in SHARDS)
    return index(values, "object", "key") if keys else index(values, "object", "version", "shard")


def inventory(expected):
    fields(expected, "batch phase pool source api scalers runners orgs")
    identifier(expected["source"])
    identifier(expected["batch"])
    require(expected["phase"] in PHASES)
    aliases = {"template", *DEPENDENCIES}
    objects = [expected["pool"]]
    for name in ("api", "scalers", "runners"):
        objects.extend(array(expected[name]))
    for grant in array(expected["orgs"]):
        fields(grant, "object version")
        identifier(grant["version"])
        objects.append(grant["object"])
    for obj in objects:
        identifier(obj)
        require(obj not in aliases)
        aliases.add(obj)


def validate(root):
    phase = root["phase"]
    stage = PHASES.index(phase)
    fields(root, "batch phase asOf scope observed evidence" +
           (" expected api pool scalers" if stage else "") +
           (" runners" if stage >= 3 else "") + (" queues" if stage == 4 else ""))
    identifier(root["batch"])
    timestamp(root["asOf"])
    scope = root["scope"]
    fields(scope, "source env project region modules")
    modules(scope["modules"])
    require(scope["modules"])
    observed = index(root["observed"], "module")
    for item in observed.values():
        fields(item, "source env project region module upstream")
        require(item["module"] in DEPENDENCIES)
        modules(item["upstream"])
    for item in [scope, *observed.values()]:
        require(item["env"] == "ultra")
        for key in ("source", "project", "region"):
            identifier(item[key])

    proofs = index(root["evidence"], "batch", "phase", "object", "source")
    for item in root["evidence"]:
        fields(item, "source batch phase object mapped at until")
        identifier(item["source"])
        identifier(item["batch"])
        if item["object"] not in DEPENDENCIES:
            identifier(item["object"])
        require(item["phase"] in PHASES and (item["mapped"] is None or type(item["mapped"]) is bool))
        timestamp(item["at"])
        timestamp(item["until"])
    groups = {}
    if stage:
        inventory(root["expected"])
        api, pool = root["api"], root["pool"]
        fields(api, "rows bindings")
        fields(pool, "rows approved compiled immutable active")
        groups["api"] = rows(api["rows"], API)
        groups["bindings"] = index(api["bindings"], "object")
        for item in api["bindings"]:
            coverage(item, binding=True)
        groups["pool_keys"] = POOL[:{"bootstrap": 12, "bound": 13}.get(phase, 14)]
        groups["pool"] = rows(pool["rows"], groups["pool_keys"])
        for key in POOL_LISTS:
            coverage(pool[key])
        groups["scalers"] = index(root["scalers"], "object")
        seen = set()
        for scaler in root["scalers"]:
            fields(scaler, "object rows mounted loaded")
            identifier(scaler["object"])
            for key in SCALER_LISTS:
                coverage(scaler[key])
            group = rows(scaler["rows"], SCALER)
            require(seen.isdisjoint(group))
            seen.update(group)
            groups["scalers"][scaler["object"]] = group
    if stage >= 3:
        groups["runners"] = rows(root["runners"], RUNNER)
    if stage == 4:
        groups["queues"] = rows(root["queues"])
    return observed, proofs, groups
