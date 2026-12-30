"""One component per publication. Reuse the verified Runner host, never a mutable tag."""
from pathlib import Path

from ci import candidate as builder
from release import candidate, native_image


def verify_inputs(component, previous, spec):
    # Only a Runner replacement executes on the host. Other publications
    # preserve its admitted scripts even if the tool ships newer ones.
    host = previous["runner_next"]
    pins = native_image.host_pins(spec, host["native_sha256"])
    if (host.get("program_source") != spec.get("program_source")
            or pins["build_sha256"] != host["build_sha256"]
            or previous["compatibility"] != spec["compatibility"]
            or previous["runner"] != spec["runner"]
            or previous["dependencies"]["runtime"] != spec["runtime"]):
        raise ValueError("incompatible base release")
    if component == "runner" and (host.get("program_source") != candidate.PROGRAM_SOURCE
                                  or not builder.reusable_runner(previous, spec)):
        raise ValueError("prepare a compatible package-v1 host before a binary-only Runner release")
    configs, migrations = candidate.snapshots()
    if (set(configs) != set(candidate.CONFIG) or not migrations
            or not previous["migrations"].items() <= migrations.items()):
        raise ValueError("incomplete snapshots or changed migration history")
    selected = dict(previous["configs"])
    if component in candidate.CONFIG:
        selected[component] = configs[component]
    if component == "api" and selected != previous["configs"]:
        raise ValueError("API-only publication requires an unchanged deployment template")
    return selected, migrations if component == "migrate" else previous["migrations"]


def prepare(component, args, sha, stage, spec):
    if component not in candidate.COMPONENTS:
        raise ValueError("unsupported component")
    if component not in builder.PROGRAMS:
        return {}
    if set(spec["programs"]) not in ({component}, set(builder.PROGRAMS)):
        raise ValueError("unexpected program pins")
    path = builder.binary(component, sha, spec, stage=Path(stage), prebuilt=getattr(args, component))
    return {component: path}


def evidence(component, sha, tag, pin, location, previous, spec, programs, tool, tool_commit):
    hashes = dict(previous["evidence"]["programs"])
    for key, path in programs.items():
        hashes[key] = candidate.digest(path)
    if component == "runner" and "sha256:" + hashes["runner"] == previous["runner_next"]["binary_digest"]:
        raise ValueError("unchanged Runner binary")
    if len(set(hashes.values())) != len(hashes) or any(
            spec["programs"][k]["sha256"] != hashes[k] for k in programs):
        raise ValueError("program pins do not match single-component scope")
    record = dict(source="cpctrl", commit=sha, tool=tool, tool_commit=tool_commit, programs=hashes,
                  component_cargo_lock=candidate.digest(builder.APPS / "Cargo.lock"))
    base = dict(tag=tag, sha256=pin, data_location=location)
    if component == "api":
        record["api_base"] = base
    else:
        record["component_base"] = dict(base, component=component)
    return record
