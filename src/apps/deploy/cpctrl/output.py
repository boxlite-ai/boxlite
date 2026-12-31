"""Stable, redacted command output for terminals and automation."""
import json
import time

from release.plan import sanitize


CODES = {"VERIFIED": 0, "PLANNED": 0, "INVALID": 2, "BLOCKED": 3,
         "FAILED": 4, "UNKNOWN": 5, "ACCEPTED": 6}


def emit(result, args, started):
    value = sanitize(dict(result, command_us=(time.monotonic_ns() - started) // 1000))
    req = value.get("request", value)
    if "request_id" in req and (args.command in ("deploy", "rollback", "configure") or
                                args.command == "release" and args.verb in ("status", "resume", "watch")):
        value["next_query"] = "cpctrl release status " + req["request_id"]
    elif "request_id" in req:
        value["next_query"] = (f"cpctrl --env {args.env} --region {args.region} operation get "
                               + req["request_id"])
        if value["status"] == "PLANNED":
            value["next_query"] = f"cpctrl --env {args.env} --region {args.region} show " + value["plan_id"]
    if args.output == "json":
        print(json.dumps(value, ensure_ascii=False, sort_keys=True, allow_nan=False), flush=True)
    else:
        print(value.pop("status"), flush=True)
        for key, data in value.items():
            print(key, json.dumps(data, ensure_ascii=False, indent=2) if isinstance(data, (dict, list)) else data)
    return CODES[result["status"]]
