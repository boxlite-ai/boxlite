"""Pin a single interrupted mock cutover across an explicit local tool upgrade."""
from dataclasses import replace
import os
import sys

from infra import rehearsal
from release import lifecycle, state


def _evidence(ctx, plan_id, checksum, source):
    from release.engine import _paths
    # Validate the original plan against its original binary and today's
    # account, state volume, project and generation. Never rewrite the plan.
    doc, digest = replace(ctx, tool=source).load_plan(plan_id, checksum)
    req = doc["request"]
    opts = req["options"]
    if (req["component"] != "regions" or req["action"] != "deploy"
            or not req["tag"].startswith("mock-") or doc["created_by"]["actor"] != ctx.actor
            or set(opts) != {"expected_version", "config_version"}
            or opts["config_version"] != opts["expected_version"] + 1):
        raise ValueError("only interrupted mock region cutovers can be transferred")
    lifecycle.check_channel(lifecycle.current(ctx))
    work, intent, receipt = _paths(ctx, req)
    rid = req["request_id"]
    prior = state.read(intent)
    proof = state.read(work / (rid + ".cutover.json"))
    identity = dict(plan_id=plan_id, digest=digest, request_id=rid, release_id=req["release_id"],
                    entry="mac-iam", actor=ctx.actor)
    if (prior["request"] != req or prior.get("drill") != "rehearse-interruption"
            or prior["phase"] != "apply" or proof["request_id"] != rid or proof["plan_sha256"] != digest
            or any(prior[k] != v for k, v in identity.items())):
        raise ValueError("cutover evidence mismatch")
    return doc, identity, receipt, work / (rid + ".patch-once.json")


def pin(base, email, destination, plan_id):
    """Called by the installer after account, source and destination verification."""
    from cpctrl import workstation as mac
    from release.engine import _owner
    old = state.read(base / "operator.json")
    source = old["tool"]
    if (old != mac.binding(email, source, "iam") or source == destination
            or source["python"] != destination["python"]):
        raise ValueError("invalid local tool transition")
    root = mac.private(mac.private(base / "ultra") / "iam")
    mount = state.identifier((root / ".state-id").read_text().strip())
    ctx = mac.Operator(root, mac.REGION, old["operator"], "install", None, destination, "20", mount)
    with state.locked(root) as fence:
        doc, identity, receipt, marker = _evidence(ctx, plan_id, None, source)
        saved = state.read(receipt)
        if (state.read(root / "active.json") != _owner(doc["request"], identity["digest"])
                or os.path.lexists(marker) or any(saved[k] != v for k, v in identity.items())
                or saved.get("drill") != "rehearse-interruption" or saved["phase"] != "apply"
                or saved["status"] != "UNKNOWN" or saved["evidence"] != {"error": "RegionDirectoryPublished"}):
            raise ValueError("no matching pending cutover")
        fence()
        return dict(identity, source=source, destination=destination)


def load(ctx, plan_id, expected, *, observe=False, finish=False):
    from cpctrl.workstation import Operator
    # Only the installed launcher supplies this pin, never CLI input or an environment variable.
    pin = getattr(sys, "_cpctrl_region_transfer", None)
    if pin and isinstance(ctx, Operator) and rehearsal.enabled.get():
        if pin["plan_id"] == plan_id:
            doc, identity, _, marker = _evidence(ctx, plan_id, expected, pin["source"])
            if (not expected or pin != dict(identity, source=pin["source"], destination=ctx.tool)
                    or not observe and finish == os.path.lexists(marker)):
                raise ValueError("cutover requires the pinned request and correct recovery phase")
            return doc, expected
    return ctx.load_plan(plan_id, expected)
