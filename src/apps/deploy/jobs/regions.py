"""Compile the per-environment mstage declaration and atomically publish one directory."""
import json
import os
from pathlib import Path
import re
from urllib.parse import urlsplit

from release.candidate import MOCK_BUCKET, ULTRA_PROJECT
from release.rollout import options as rollout

ROOT = Path(__file__).resolve().parents[4]
MSTAGE = Path(os.getenv("CP_MSTAGE_PATH", ROOT / "apps/infra/.mstage.config.json"))
MAX_SAFE = 2**53 - 1
ULTRA_MOCK_MAX_INSTANCES = 4

# The shared reader accepts exactly one region and metadata. Reject stale
# field sets and policy revisions before publishing any new values.
PUBLISH = """
local meta = redis.call("HGET", KEYS[1], "meta")
if ARGV[5] and (meta ~= ARGV[5] or redis.call("HGET", KEYS[1], ARGV[3]) ~= ARGV[6]) then return -1 end
local expected = tonumber(ARGV[1])
local version = cjson.decode(ARGV[2]).config_version
if not meta and redis.call("EXISTS", KEYS[1]) == 1 then return -1 end
if meta then
  local prior = redis.call("HGET", KEYS[1], ARGV[3])
  if not prior or redis.call("HLEN", KEYS[1]) ~= 2 then return -1 end
  if cjson.decode(prior).policy_version > cjson.decode(ARGV[4]).policy_version then return -1 end
end
local current = meta and cjson.decode(meta).config_version or 0
if version == current then
  if meta == ARGV[2] and redis.call("HGET", KEYS[1], ARGV[3]) == ARGV[4] then
    return 0
  end
  return -1
end
if current ~= expected or version <= current then return -1 end
redis.call("HSET", KEYS[1], "meta", ARGV[2], ARGV[3], ARGV[4])
return 1
"""


def integer(value, low=0, high=MAX_SAFE):
    if type(value) is not int or not low <= value <= high:
        raise ValueError("invalid integer or version")
    return value


def endpoint(value, service, env, protocol):
    url = urlsplit(value)
    if not url.port or value != f"{protocol}://{service}.{env}.internal:{url.port}":
        raise ValueError("cross-environment or unstable service endpoint")
    return value


def unique(values, pattern):
    if (not isinstance(values, list) or not values or len(set(values)) != len(values)
            or any(not re.fullmatch(pattern, item) for item in values)):
        raise ValueError("invalid candidates, duplicates or empty set")
    return values


def compile_pool(env, deploy, stacks, version):
    pool = deploy["autoscaler"]["pools"]["next"]
    if "testScaleIn" in pool and (env != "ultra" or type(pool["testScaleIn"]) is not bool):
        raise ValueError("testScaleIn requires ultra and a boolean value")
    region = stacks["network"]["region"]
    [area] = pool["regions"]
    if area["regionId"] != region or not re.fullmatch("[a-z]+-[a-z]+[0-9]+", region):
        raise ValueError("pool outside local subnet")
    if any(type(flag) is not bool for flag in (pool["enabled"], area["allowCreate"], area["allowScaleOut"])):
        raise ValueError("invalid activation flags")
    mode = pool["mode"] if pool["enabled"] else "observe"
    ratio = pool["reserveRatio"]
    if mode not in ("observe", "scale_out", "auto") or not 0 < ratio < 0.4:
        raise ValueError("invalid activation mode or reserve")
    zones = unique(area["zones"], region + "-[a-z]")
    names = unique(area["machineTypes"], r"[a-z0-9]+(-[a-z0-9]+)+")
    storage = area["storage"]
    boot, data = storage["bootDisk"], storage["dataDisk"]
    if boot["type"] != "hyperdisk-balanced" or data["type"] != boot["type"] or data["enabled"] is not True:
        raise ValueError("both Hyperdisks required")
    disks = dict(boot_gib=integer(boot["sizeGiB"], 10, 65536),
                 data_gib=integer(data["sizeGiB"], 10, 65536),
                 iops=integer(data["iops"], 3000, 160000),
                 throughput_mibps=integer(data["throughputMiBps"], 140, 2400))
    runner = stacks["runner-infra"]
    machines = []
    seen = set()
    for q in area["qualifications"]:
        key = (q["machine"], q["zone"])
        if (key in seen or key[0] not in names or key[1] not in zones
                or q["templateVersion"] != runner["template_version"]
                or "kvm" not in q["capabilities"] or q["storage"] != storage
                or not q["evidence"] or (mode != "observe" and q["evidence"].startswith("example-"))):
            raise ValueError("unqualified machine, template or disk combination")
        seen.add(key)
        machines.append(dict(machine=key[0], zone=key[1], capabilities=q["capabilities"],
                             cost=integer(q["costMicros"], 1)))
    if set(names) != {m["machine"] for m in machines}:
        raise ValueError("each machine requires at least one qualified zone")
    if max(pool["minInstances"], area["minInstances"]) > min(pool["maxInstances"], area["maxInstances"]):
        raise ValueError("incompatible pool bounds")

    def bounds(source):
        return dict(min_instances=integer(source["minInstances"], high=2**32-1),
                    max_instances=integer(source["maxInstances"], high=2**32-1))

    directory = dict(config_version=integer(version, 1), **bounds(pool), regions=[
        dict(region_id=region, allow_create=area["allowCreate"], allow_scale_out=area["allowScaleOut"],
             policy_version=integer(area["policyVersion"], 1), zones=zones, machine_types=names,
             **bounds(area))])
    gke = stacks["gke"]
    endpoints = dict(api=endpoint(gke["api"], "api", env, "https"),
                     envoy=endpoint(gke["envoy"], "envoy", env, "redis"),
                     otlp=endpoint(stacks["observability"]["otlp"], "otel", env, "http"))
    cloud = dict(environment=env, project=gke["project"], region=region, pool_id=f"{env}-{region}-next",
                 config_version=version, network=stacks["network"]["network"], subnet=stacks["network"]["subnet"],
                 bucket=runner["bucket"], template=runner["template"], template_version=runner["template_version"],
                 endpoints=endpoints, storage=disks, machines=machines,
                 safety={k: integer(v) for k, v in pool["safety"].items()},
                 hourly_budget_micros=integer(pool["hourlyBudgetMicros"], 1))
    slices = unique(pool["slices"], r"[0-9]+")
    if len(slices) > 256:
        raise ValueError("too many queue slices")
    result = dict(mode=mode, pool=directory, gcp=cloud, reserve_ratio=ratio, slices=slices)
    if env == "ultra":
        result["test_scale_in"] = pool.get("testScaleIn", False)
    validate_scope(result)
    return result


def validate_scope(settings):
    cloud = settings["gcp"]
    if integer(cloud["config_version"], 1) != integer(settings["pool"]["config_version"], 1):
        raise ValueError("pool and GCP configuration version mismatch")
    if cloud["environment"] != "ultra":
        if settings.get("test_scale_in") or cloud["bucket"].startswith("ultra-"):
            raise ValueError("ultra settings cannot be used in another environment")
        return
    if (cloud["project"] != ULTRA_PROJECT or cloud["network"] != "ultra" or cloud["subnet"] != "ultra"
            or cloud["template"] != f"ultra-runner-{cloud['template_version']}"
            or cloud["pool_id"] != f"ultra-{cloud['region']}-next"
            or not re.fullmatch("ultra-[a-z0-9-]+", cloud["bucket"])
            or type(settings.get("test_scale_in", False)) is not bool):
        raise ValueError("foreign resource in ultra settings")
    if settings.get("test_scale_in") and not re.fullmatch(MOCK_BUCKET, cloud["bucket"]):
        raise ValueError("testScaleIn requires an ultra mock bucket")
    if cloud["bucket"].startswith("ultra-mock-") and min(
            settings["pool"]["max_instances"], settings["pool"]["regions"][0]["max_instances"]) > ULTRA_MOCK_MAX_INSTANCES:
        raise ValueError(f"mock pool exceeds {ULTRA_MOCK_MAX_INSTANCES} hosts")
    for key, role, protocol in (("api", "api", "https"), ("envoy", "envoy", "redis"),
                                ("otlp", "otel", "http")):
        endpoint(cloud["endpoints"][key], role, "ultra", protocol)


def config_name(env):
    return "ultra-pool" if env == "ultra" else "cp-pool"


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False)


def publish(settings, expected, ops, *, trial=None):
    validate_scope(settings)
    version = settings["pool"]["config_version"]
    if integer(expected) >= version:
        raise ValueError("rollback requires a higher version")
    env = settings["gcp"]["environment"]
    directory = settings["pool"].copy()
    [area] = directory.pop("regions")
    region = area["region_id"]
    meta = canonical(dict(directory, region_order=[region]))
    entry = canonical(area)
    raw = canonical(settings)
    before = ()
    if trial is None:
        ops.config(f"{config_name(env)}-v{version}", raw, immutable=True)
    else:
        before = trial.freeze(ops, raw)
    key = f"bl:v1:{env}:regions"
    changed = ops.redis("EVAL", PUBLISH, "1", key, str(expected), meta, region, entry, *before)
    if changed not in (0, 1) or (trial is not None and changed != 1):
        raise ValueError("directory compare-and-set conflict")
    if ops.redis("HMGET", key, "meta", region) != [meta, entry]:
        raise RuntimeError("inconsistent directory readback")
    if trial is not None:
        trial.stop(ops)
        raise RuntimeError("unexpected rehearsal continuation")
    ops.config(config_name(env), raw, immutable=False)
    return version
