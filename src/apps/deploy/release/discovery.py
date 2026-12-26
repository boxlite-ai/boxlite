"""Read-only regional GCE and Valkey observations for Runner release gates."""

import os
import re
import socket
import ssl
from urllib.parse import urlsplit
from uuid import UUID


class Blocked(RuntimeError):
    """The evidence is insufficient to advance the current release."""


def require(condition, reason):
    if not condition:
        raise Blocked(reason)


def name(value):
    require(isinstance(value, str) and re.fullmatch("[a-z0-9][a-z0-9-]{0,62}", value),
            "Invalid GCE resource name")
    return value


def pages(get, path, fields, **query):
    seen = set()
    params = {"fields": f"kind,id,items({fields}),nextPageToken,warning", **query}
    while True:
        page = get(path, **params)
        if "warning" in page:
            require(page["warning"]["code"] == "NO_RESULTS_ON_PAGE", f"Incomplete page in {path}")
        # GCE omits items for an empty zone. Only trust a complete, identified list.
        if "items" not in page and "warning" not in page:
            kind = {"instances": "compute#instanceList", "disks": "compute#diskList"}[path.rsplit("/", 1)[1]]
            require(not seen and "nextPageToken" not in page and page.get("kind") == kind
                    and page.get("id") == path.removeprefix("compute/v1/"), f"Missing GCE page in {path}")
        yield from page.get("items", [])
        if "nextPageToken" not in page:
            return
        token = page["nextPageToken"]
        require(token and token not in seen, f"Broken GCE page chain in {path}")
        seen.add(token)
        params["pageToken"] = token


def bind_disks(get, path, hosts):
    # A disk selfLink names the resource. A replacement can reuse that link,
    # but never inherits the numeric resource id.
    if not hosts:
        return
    by_link = {}
    for disk in pages(get, path, "id,selfLink"):
        link, key = disk["selfLink"], disk["id"]
        require(re.fullmatch("[1-9][0-9]{0,19}", key) and by_link.setdefault(link, key) == key,
                f"Missing or conflicting disk identity in {path}")
    seen = set()
    for host in hosts:
        numeric = []
        for link in host["disks"]:
            key = by_link.get(link)
            require(key and key not in seen, f"Missing or shared disk for {host['id']}")
            seen.add(key)
            numeric.append(key)
        host["disk_ids"] = numeric


def bind_runtime(get, path, hosts):
    """Only request metadata for the already selected Runners, in bounded URL batches."""
    fields = "id,name,zone,labels,metadata(items(key,value))"
    for offset in range(0, len(hosts), 50):
        group = {h["name"]: h for h in hosts[offset:offset + 50]}
        selector = " OR ".join(f'(name = "{name}")' for name in group)
        seen = {}
        for vm in pages(get, path, fields, filter=selector):
            host = group.get(vm["name"])
            if not host:
                continue
            labels = vm.get("labels", {})
            require(vm["id"] == host["id"] and vm["zone"].endswith(
                        f'/projects/{host["project"]}/zones/{host["zone"]}')
                    and all(labels.get(key) == value for key, value in host["labels"].items())
                    and ("channel" not in host or labels.get("boxlite-channel") == host["channel"]),
                    f"Changed Runner identity on {host['id']}")
            # Never copy other metadata (including startup scripts) into release state.
            pins = [item.get("value") for item in vm.get("metadata", {}).get("items", [])
                    if item["key"] == "boxlite-native-sha256"]
            require(seen.setdefault(host["name"], pins) == pins, "Changing native runtime identity")
            if pins:
                require(len(pins) == 1 and isinstance(pins[0], str) and re.fullmatch("[0-9a-f]{64}", pins[0]),
                        f"Invalid native runtime identity for {host['id']}")
                host["native_sha256"] = pins[0]
        require(seen.keys() == group.keys(), "Incomplete runtime metadata inventory")


def discover(get, project, region, env, *, fixed=True):
    """Never filter on boxlite-host, including on the first GCE page."""
    if env == "ultra":
        from release.candidate import ULTRA_PROJECT
        require(ULTRA_PROJECT and project == ULTRA_PROJECT, "Wrong ultra project")
    prefix = "ultra-next-" if env == "ultra" else "next-"
    region_path = f"compute/v1/projects/{name(project)}/regions/{name(region)}"
    zones = get(region_path)["zones"]
    require(zones and len(set(zones)) == len(zones), "Missing or duplicate GCE zones")
    selected = {}
    identities = set()
    for link in zones:
        zone = name(link.split("/")[-1])
        require(zone.startswith(region + "-") and link.endswith(f"/projects/{project}/zones/{zone}"),
                "Zone outside the selected region")
        path = f"compute/v1/projects/{project}/zones/{zone}/instances"
        local = []
        fields = "id,name,selfLink,zone,status,labels,disks(source,deviceName,autoDelete)"
        for vm in pages(get, path, fields):
            labels = vm.get("labels", {})
            instance = name(vm["name"])
            if env == "ultra" and instance.startswith(prefix):
                require(labels.get("boxlite-stage") == env and labels.get("boxlite-pool") == "next",
                        "Missing or conflicting ultra ownership")
            if labels.get("boxlite-stage") != env or labels.get("boxlite-pool") != "next":
                continue
            require(labels.get("boxlite-role") == "runner", f"Missing Runner role in {zone}")
            vm_id = vm["id"]
            require(re.fullmatch("[1-9][0-9]{0,19}", vm_id), "Invalid instance id")
            plan = name(labels["boxlite-plan"])
            require(instance.startswith(f"{prefix}{plan}-") and vm["zone"] == link
                    and vm["selfLink"].endswith(f"/projects/{project}/zones/{zone}/instances/{instance}"),
                    f"Plan or instance identity mismatch for {vm_id}")
            host = labels.get("boxlite-host")
            require(host == vm_id or (not fixed and host is None),
                    f"Missing or conflicting unique label for {vm_id}")
            disks = [d["source"] for d in vm["disks"]]
            require(len(set(disks)) == len(disks) == 2 and vm["disks"][1]["deviceName"] == "data"
                    and vm["disks"][1]["autoDelete"] is False
                    and all(d.startswith(link + "/disks/") for d in disks), f"Invalid Runner disks for {vm_id}")
            keys = ("stage", "pool", "role", "plan", "host")
            record = dict(id=vm_id, zone=zone, project=project, name=instance, plan=plan,
                          labels={f"boxlite-{k}": labels.get(f"boxlite-{k}") for k in keys},
                          disks=disks, status=vm["status"])
            if env == "ultra":
                require(labels.get("boxlite-channel") in {"mock", "release"}, "Missing ultra release channel")
                record["channel"] = labels["boxlite-channel"]
            if vm_id in selected:
                require(selected[vm_id] == record, f"Conflicting GCE pages for {vm_id}")
                continue
            require((zone, instance) not in identities, f"Replaced instance {instance}")
            identities.add((zone, instance))
            selected[vm_id] = record
            local.append(record)
        bind_disks(get, f"compute/v1/projects/{project}/zones/{zone}/disks", local)
        bind_runtime(get, path, local)
    return dict(sorted(selected.items(), key=lambda item: (item[1]["zone"], int(item[0]))))


def exact_selection(live, hosts):
    require(hosts and len({h["zone"] for h in hosts}) == 1, "Expected a single non-empty zone batch")
    expected = {h["id"] for h in hosts}
    require(len(expected) == len(hosts), "Duplicate assignment target")
    for h in hosts:
        require(h["labels"]["boxlite-host"] == h["id"] and h == live.get(h["id"]),
                f"Stale machine or labels for {h['id']}")
    groups = [dict(labels=h["labels"]) for h in hosts]
    selected = {vm_id for vm_id, vm in live.items() if vm["zone"] == hosts[0]["zone"]
                and any(g["labels"].items() <= vm["labels"].items() for g in groups)}
    require(selected == expected, "OS Config selector does not match the exact batch")
    return groups


def read_response(stream):
    head = stream.readline(1024)
    require(head.endswith(b"\r\n"), "Incomplete Valkey response")
    if head.startswith(b"+"):
        return head[1:-2].decode()
    require(head[:1] in (b"$", b"*"), "Envoy rejected Valkey read")
    n = int(head[1:-2])
    require(0 <= n <= 1_000_000, "Invalid Valkey response length")
    if head.startswith(b"*"):
        return [read_response(stream) for _ in range(n)]
    value = stream.read(n + 2)
    require(len(value) == n + 2 and value.endswith(b"\r\n"), "Incomplete Valkey string")
    return value[:-2].decode()


def registrations(env, region):
    """Read from the environment Envoy endpoint using bounded RESP2 pipelines."""
    u = urlsplit(os.environ["CP_VALKEY_URL"])
    require(u.scheme in ("redis", "rediss") and u.hostname == f"envoy.{env}.internal"
            and u.port and not u.username and not u.password, "Unexpected Valkey endpoint")
    from release import private_link
    raw = private_link.connect(u.hostname, u.port) if private_link.active() else socket.create_connection(
        (u.hostname, u.port), timeout=10)
    sock = ssl.create_default_context().wrap_socket(raw, server_hostname=u.hostname) if u.scheme == "rediss" else raw
    with sock, sock.makefile("rb") as stream:
        def pipeline(commands):
            def encode(command):
                parts = [arg.encode() for arg in command]
                return f"*{len(parts)}\r\n".encode() + b"".join(
                    f"${len(p)}\r\n".encode() + p + b"\r\n" for p in parts)
            sock.sendall(b"".join(encode(c) for c in commands))
            return [read_response(stream) for _ in commands]

        if os.getenv("REDISCLI_AUTH"):
            require(pipeline([["AUTH", os.environ["REDISCLI_AUTH"]]]) == ["OK"], "Valkey authentication failed")
        prefix = f"bl:v1:{env}"
        directory = ["SMEMBERS", f"{prefix}:region:{region}:runners"]
        ids = sorted(pipeline([directory])[0])
        result = {}
        for start in range(0, len(ids), 128):
            batch = ids[start:start+128]
            require(all(re.fullmatch(r"[\w.-]+", rid) for rid in batch), "Invalid Runner ID")
            responses = iter(pipeline([["HGETALL", f"{prefix}:runner:{{{rid}}}:{kind}"]
                                      for rid in batch for kind in ("reg", "snapshot", "ledger")]))
            for rid in batch:
                records = []
                for _ in range(3):
                    fields = next(responses)
                    record = dict(zip(fields[::2], fields[1::2], strict=True))
                    require(record.get("runner_id") == rid and record["region_id"] == region,
                            f"Missing or wrong Runner record {rid}")
                    records.append(record)
                key = records[0]["vm_instance_id"]
                require(key not in result, f"Multiple active registrations for {key}")
                result[key] = records
        require(ids == sorted(pipeline([directory])[0]), "Runner directory changed")
        return result


def valid_process(value):
    try:
        process = UUID(value)
    except (ValueError, AttributeError, TypeError):
        return False
    return process.int != 0 and value == str(process)


def check_version(vm, records, plan, now_ms, *, digest=None, stopped=False, previous=None):
    reg, snap, ledger = records
    key = vm["id"]
    require(vm["status"] == "RUNNING" and reg["vm_instance_id"] == key
            and reg["zone"] == vm["zone"] and reg["project_id"] == vm["project"]
            and plan["plan_id"] == vm["plan"] and plan["vm_instance_id"] == key
            and plan["verified"] is True and plan["retiring"] is False,
            f"Unverified plan, ownership or retirement for {key}")
    require(all(reg["physical_" + unit] == snap["physical_" + unit]
                and int(snap["physical_" + unit]) > 0 for unit in ("cpu_milli", "mem_mib", "disk_bytes"))
            and (snap["event_seq"] != ledger["applied_through"]
                 or all(snap["allocated_" + unit] == ledger["allocated_" + unit]
                        for unit in ("cpu_milli", "mem_mib")))
            and int(snap["acked_seq"]) <= min(int(snap["event_seq"]), int(ledger["applied_through"]))
            and int(snap["sampled_through"]) <= min(int(snap["event_seq"]), int(ledger["applied_through"])),
            f"Runner capacity reconciliation incomplete for {key}")
    require(reg["runner_id"] == snap["runner_id"] == ledger["runner_id"]
            and reg["region_id"] == snap["region_id"] == ledger["region_id"]
            and reg["runner_process_id"] == snap["runner_process_id"] == ledger["runner_process_id"]
            and valid_process(reg["runner_process_id"]) and reg["data_disk_ref"]
            and 0 < int(reg["boot_seq"]) < 1 << 53
            and int(reg["control_rev"]) > 0
            and reg["control_rev"] == snap["applied_control_rev"]
            and snap["retiring"] == snap["retired"] == "0"
            and snap["heartbeat_seq"] == snap["snapshot_seq"]
            and snap["heartbeat_at_ms"] == snap["snapshot_at_ms"]
            and snap["heartbeat_valid_until_ms"] == snap["snapshot_valid_until_ms"]
            and snap["snapshot_seq"] == ledger["applied_snapshot_seq"]
            and snap["sampled_through"] == ledger["sampled_through"]
            and all(snap[k] == ledger[k] and 0 < int(snap[k]) < 1 << 53
                    for k in ("stream_epoch", "ledger_epoch"))
            and snap["health"] == "ready" and int(reg["route_until_ms"]) > now_ms,
            f"Inconsistent Runner registration or ledger for {key}")
    for kind in ("heartbeat", "snapshot"):
        require(int(snap[f"{kind}_seq"]) > 0
                and int(snap[f"{kind}_at_ms"]) < int(snap[f"{kind}_valid_until_ms"])
                and int(snap[f"{kind}_at_ms"]) <= now_ms <= int(snap[f"{kind}_valid_until_ms"])
                <= int(snap[f"{kind}_at_ms"]) + 60_000,
                f"Expired {kind} for {key}")
    actual = reg["binary_digest"]
    require(re.fullmatch("sha256:[a-f0-9]{64}", actual) and actual == (digest or plan["binary_digest"]),
            f"Actual executable mismatch for {key}")
    require(reg["draining"] == str(int(stopped))
            and snap["accepting_create"] == snap["accepting_start"] == str(int(not stopped)),
            f"Incorrect admission state for {key}")
    if previous:
        require(previous["runner_process_id"] != reg["runner_process_id"]
                and int(previous["boot_seq"]) < int(reg["boot_seq"])
                and int(reg["control_rev"]) >= int(previous["control_rev"])
                and previous["runner_id"] == reg["runner_id"]
                and previous["data_disk_ref"] == reg["data_disk_ref"],
                f"Restart did not replace the original process for {key}")
    return {k: reg[k] for k in ("runner_id", "runner_process_id", "boot_seq", "control_rev",
                                 "binary_digest", "data_disk_ref", "vm_instance_id")}
