"""Compare explicit prost tags and discriminants with checked-in wire manifests.

This parser accepts only the control plane's Rust derive layout. A new attribute
shape must be described here before it can pass the schema check.
"""

import json
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1] / "crates/contracts"
FIELD = re.compile(
    r'#\[prost\(([^)]+)\)\]\s*pub\s+(\w+)\s*:\s*([^,]+),'
)


def source():
    return "\n".join((ROOT / "src" / path).read_text()
                     for path in ("rpc/messages.rs", "types/mod.rs"))


def manifests():
    paths = list((ROOT / "tests/fixtures").glob("v*/numbers.json"))
    if not paths:
        raise ValueError("missing wire manifest")
    return [json.loads(path.read_text()) for path in sorted(paths, key=lambda p: int(p.parent.name[1:]))]


def message(body):
    fields = {}
    for attrs, name, rust_type in FIELD.findall(body):
        parts = [part.strip() for part in attrs.split(",")]
        tag = re.fullmatch(r'tag\s*=\s*"(\d+)"', parts.pop())
        if not tag or tag[1] in fields or not parts:
            raise ValueError(f"missing or duplicate tag for {name}")
        wire_type = parts.pop(0)
        repeated = parts == ["repeated"]
        if parts not in ([], ["optional"], ["repeated"]):
            raise ValueError(f"unsupported cardinality for {name}")
        enum = re.fullmatch(r'enumeration\s*=\s*"(\w+)"', wire_type)
        if wire_type == "message":
            wrapper = "Vec" if repeated else "Option"
            subtype = re.fullmatch(rf"{wrapper}<(\w+)>", rust_type.strip())
            if not subtype or not parts:
                raise ValueError(f"unsupported message type for {name}")
            wire_type = subtype[1]
        elif enum:
            wire_type = enum[1]
        elif parts == ["optional"]:
            wire_type += "?"
        fields[tag[1]] = f"{name}:{wire_type}" + ("[]" if repeated else "")
    if len(fields) != body.count("#[prost(") or len(fields) != len(re.findall(r"\bpub\s+\w+\s*:", body)):
        raise ValueError("unrecognized message declaration")
    return fields


def check(text, versions):
    text = re.sub(r"//[^\n]*", "", text)
    actual = {name: message(body) for name, body in
              re.findall(r"pub struct (\w+)\s*\{([^{}]*)\}", text) if "#[prost(" in body}
    enums = {name: {int(tag): variant for variant, tag in
                    re.findall(r"(\w+)\s*=\s*(-?\d+)\s*,", body)}
             for name, body in re.findall(r"pub enum (\w+)\s*\{([^{}]*)\}", text)}
    latest = versions[-1]
    if actual.keys() != latest["messages"].keys() or enums.keys() != latest["enums"].keys():
        raise ValueError("wire type inventory changed")
    for version in versions:
        for name, fields in version["messages"].items():
            for tag, assignment in fields.items():
                current = latest["messages"][name].get(tag)
                if current not in (assignment, "-"):
                    raise ValueError(f"reassigned {name}.{tag}")
        for name, variants in version["enums"].items():
            if latest["enums"][name][:len(variants)] != variants:
                raise ValueError(f"changed {name} discriminants")
    for name, fields in latest["messages"].items():
        expected = {tag: field for tag, field in fields.items() if field != "-"}
        if actual[name] != expected:
            raise ValueError(f"{name} fields differ from the wire manifest")
    for name, variants in latest["enums"].items():
        if enums[name] != dict(enumerate(variants)):
            raise ValueError(f"{name} values differ from the wire manifest")
    return sum(len(fields) for fields in actual.values()), sum(len(v) for v in enums.values())


if __name__ == "__main__":
    tags, values = check(source(), manifests())
    print(f"Verified {tags} field tags and {values} enum values")
