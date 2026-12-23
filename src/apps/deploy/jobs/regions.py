"""Compile the per-environment mstage declaration and atomically publish one directory."""
import json
from pathlib import Path
import re
from urllib.parse import urlsplit

from release.rollout import options as rollout

ROOT = Path(__file__).resolve().parents[4]
MSTAGE = ROOT / "apps/infra/.mstage.config.json"
MAX_SAFE = 2**53 - 1

# The shared reader accepts exactly one region and metadata. Reject stale
# field sets and policy revisions before publishing any new values.
PUBLISH = """
local meta = redis.call("HGET", KEYS[1], "meta")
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
    return dict(mode=mode, pool=directory, gcp=cloud, reserve_ratio=ratio, slices=slices)


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False)


def publish(settings, expected, ops):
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
    ops.config(f"cp-pool-v{version}", raw, immutable=True)
    key = f"bl:v1:{env}:regions"
    if ops.redis("EVAL", PUBLISH, "1", key, str(expected), meta, region, entry) not in (0, 1):
        raise ValueError("directory compare-and-set conflict")
    if ops.redis("HMGET", key, "meta", region) != [meta, entry]:
        raise RuntimeError("inconsistent directory readback")
    ops.config("cp-pool", raw, immutable=False)
    return version
