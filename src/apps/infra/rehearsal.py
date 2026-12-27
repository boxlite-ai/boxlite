"""Reviewed capacity steps for disposable, personal ultra generations."""
from contextlib import contextmanager
from contextvars import ContextVar
import json
from pathlib import Path
import re

from infra import run

enabled = ContextVar("ultra_rehearsal", default=False)

# The first choice is the initial shape. A plan can only alternate between
# these values. Neither storage replacement nor machine replacement is allowed.
SHAPES = {
    "gke": {"nodeLimit": (3, 2)},
    "alloydb": {"cpus": (2, 4), "readNodes": (1, 2)},
    "valkey": {"shards": (1, 2), "replicas": (1, 2)},
    "observability": {"cpu": ("1", "1100m"), "memory": ("2Gi", "2304Mi")},
}


def initial(module, raw):
    if module == "runner-infra":
        return _render(raw, {"mockFirstBoot": True})
    if module not in SHAPES:
        return raw
    settings = {key: values[0] for key, values in SHAPES[module].items()}
    if module == "alloydb":
        settings.update(availabilityType="REGIONAL", readPool=True)
    return _render(raw, settings)


def _render(raw, settings):
    # Only edit the simple scalar block of the bundled ultra declaration.
    # Preserve Pulumi's generated encryption salt and all other fields.
    if raw.splitlines().count("config:") != 1 or "  cp:environment: ultra" not in raw.splitlines():
        raise ValueError("unexpected rehearsal configuration")
    for key, value in settings.items():
        field = "  cp:" + key + ":"
        line = field + " " + json.dumps(value)
        pattern = "^" + re.escape(field) + " [^\\n]*$"
        raw, count = re.subn(pattern, line, raw, flags=re.MULTILINE)
        if count > 1:
            raise ValueError("duplicate rehearsal setting")
        if not count:
            raw = raw.replace("config:\n", "config:\n" + line + "\n", 1)
    return raw


def sized(module, raw, options):
    from infra.capacity import FIELDS
    settings = {FIELDS[key][0]: value for key, value in options.items()}
    if not settings or any(value not in SHAPES.get(module, {}).get(key, ())
                           for key, value in settings.items()):
        raise ValueError("outside reviewed rehearsal sizes")
    changes = 0
    for key, value in settings.items():
        prefix = f"  cp:{key}: "
        options_for_field = SHAPES[module][key]
        current = next((line[len(prefix):] for line in raw.splitlines() if line.startswith(prefix)), None)
        if current is None:
            before = options_for_field[0]
        else:
            # Pulumi can serialize an integer config value as a quoted scalar.
            # Match only the exact forms of a reviewed size, preserving its type.
            before = next((v for v in options_for_field if current in (str(v), json.dumps(str(v)))), None)
        if before is None or type(before) is not type(value):
            raise ValueError("unrecognized rehearsal size")
        changes += before != value
    if changes > 1:
        raise ValueError("change only one resource dimension at a time")
    return _render(raw, settings)


@contextmanager
def preview_config(module, options):
    from infra import isolation
    managed = isolation.managed()
    if not enabled.get() and not managed:
        yield
        return
    if not (isolation.personal() or managed) or run.ROOT.is_relative_to(Path.cwd()):
        raise ValueError("isolated stack required")
    path = run.ROOT / module / "Pulumi.ultra.yaml"
    original = path.read_text()
    try:
        path.write_text(sized(module, original, options))
        yield
    finally:
        path.write_text(original)


def first_boot(project, bucket):
    import base64
    if not re.fullmatch("[a-z][a-z0-9-]{4,28}[a-z0-9]", project) or not re.fullmatch(
            "ultra-mock-[a-z0-9-]+", bucket):
        raise ValueError("only a private rehearsal bucket can bootstrap a stock image")
    deploy = Path(__file__).resolve().parents[1] / "deploy"
    image = deploy / "runner-image"
    files = [image / key for key in ("runner-metadata", "mock-runner-env", "runner-next.service")]
    files.append(deploy / "scripts/install-runner-next")
    assets = {path.name: base64.b64encode(path.read_bytes()).decode("ascii") for path in files}
    script = (image / "ultra-first-boot").read_text()
    return script.replace("__REHEARSAL_INPUTS__", repr((project, bucket, assets)))
