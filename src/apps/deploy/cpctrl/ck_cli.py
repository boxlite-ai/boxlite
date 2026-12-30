"""Personal CLI for ad-hoc SQL. The management command line never contains SQL."""
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time

from release import candidate, ck, operator_profile, plan, state

REMOTE = "sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json ck serve"
HINTS = {
    "READER_NOT_CONFIGURED": "Ask the administrator to verify the reader configuration.",
    "READER_ACCESS_DENIED": "Run cpctrl login ultra and check your personal reader UID grant.",
    "READER_CONNECTION_FAILED": "Check the Ready Pod, private route and TLS. Preview cpctrl access refresh-ck.",
    "INVALID_QUERY_REQUEST": "Check cpctrl version, the approved management manifest and the SQL encoding.",
    "RESULT_TOO_LARGE": "Select fewer columns, narrow the time range or add LIMIT.",
    "INVALID_RESULT_USE_DEFAULT_FORMAT": "Remove FORMAT and use the default JSONCompact response.",
    "AUDIT_UNAVAILABLE": "Ask the administrator to verify the audit directory and available space.",
    "ACCESS_DENIED": "Use only the approved telemetry tables.",
    "SYNTAX_ERROR": "Submit one statement at a time and check the SQL syntax.",
}


def add(commands):
    verbs = commands.add_parser("ck", help="read ultra telemetry with ClickHouse SQL",
                                allow_abbrev=False).add_subparsers(dest="verb", required=True)
    one = verbs.add_parser("query", allow_abbrev=False, help="submit one SQL statement")
    inputs = one.add_mutually_exclusive_group(required=True)
    inputs.add_argument("sql", nargs="?")
    inputs.add_argument("--file", type=Path, help="UTF-8 SQL file or - for stdin")
    verbs.add_parser("shell", help="interactive SQL, terminate with ; or a separate line containing \\g")
    verbs.add_parser("serve", help="restricted management transport")


def statement(args):
    if args.sql is not None:
        return ck.validate_sql(args.sql)
    if args.file == Path("-"):
        raw = sys.stdin.buffer.read(ck.MAX_SQL + 1)
    else:
        path = Path(os.getenv("CP_OPERATOR_CWD", ".")) / args.file
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
            if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                raise ValueError("expected a regular SQL file")
            raw = f.read(ck.MAX_SQL + 1)
    try:
        return ck.validate_sql(raw.decode("utf-8-sig"))
    except UnicodeDecodeError:
        raise ValueError("expected UTF-8 SQL") from None


def submit(command, manifest, sql):
    data = dict(manifest=manifest, sql=ck.validate_sql(sql))
    start = time.monotonic_ns()
    try:
        proc = subprocess.run([*command, REMOTE], input=json.dumps(data, ensure_ascii=False).encode(),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60)
    except subprocess.TimeoutExpired:
        raise ValueError("SSH query timed out. The submitted query may still be running.") from None
    if proc.returncode == 255:
        raise ValueError("SSH failed. Check IAP and OS Login using cpctrl login ultra.")
    if proc.returncode not in (0, 3) or len(proc.stdout) > 8 * ck.MAX_RESULT:
        raise ValueError("check IAP, the matching management version and the restricted ck serve launcher")
    result = json.loads(proc.stdout, object_pairs_hook=candidate.distinct)
    if result["status"] != ("VERIFIED" if proc.returncode == 0 else "BLOCKED"):
        raise ValueError("invalid query status")
    if result["status"] == "VERIFIED":
        state.identifier(result["query_id"])
        if (not isinstance(result["columns"], list) or not isinstance(result["rows"], list)
                or len(result["rows"]) > ck.MAX_ROWS or type(result["elapsed_us"]) is not int
                or any(not isinstance(row, list) or len(row) != len(result["columns"])
                       for row in result["rows"])):
            raise ValueError("invalid query result")
    elif result.get("reason") in HINTS:
        result["hint"] = HINTS[result["reason"]]
    result["roundtrip_us"] = (time.monotonic_ns() - start) // 1000
    return result


def display(result):
    def cell(value):
        if isinstance(value, str):
            return json.dumps(value, ensure_ascii=False)[1:-1]
        return json.dumps(value, ensure_ascii=False, allow_nan=False)

    value = plan.sanitize(result)
    for row in [value["columns"], *value["rows"]]:
        text = "\t".join(cell(field) for field in row)
        print("".join(c if c.isprintable() or c == "\t" else ascii(c)[1:-1] for c in text))
    trip = f' | SSH round trip {value["roundtrip_us"] / 1000:.1f} ms' if "roundtrip_us" in value else ""
    print(f'{len(value["rows"])} rows | manager {value["elapsed_us"] / 1000:.1f} ms{trip} | {value["query_id"]}',
          file=sys.stderr)


def shell(command, manifest):
    if not sys.stdin.isatty():
        raise ValueError("ck shell needs a terminal, use ck query --file - for stdin")
    print("Use ; at end of line or \\g on a new line. \\r clears input. \\q exits.", file=sys.stderr)
    lines = []
    while True:
        try:
            line = input("... " if lines else "ck> ")
            if line.strip() in (r"\q", "exit", "quit"):
                break
            if line.strip() == r"\r":
                lines.clear()
                continue
            if line.strip() != r"\g":
                if not lines and not line.strip():
                    continue
                lines.append(line)
                if len("\n".join(lines).encode()) > ck.MAX_SQL:
                    raise ValueError("statement too large")
                if not line.rstrip().endswith(";"):
                    continue
            sql = "\n".join(lines)
            lines.clear()
            result = submit(command, manifest, sql)
            if result["status"] == "VERIFIED":
                display(result)
            else:
                print(json.dumps(plan.sanitize(result), ensure_ascii=True), file=sys.stderr)
        except EOFError:
            break
        except KeyboardInterrupt:
            lines.clear()
            print("\nCancelled locally. A submitted query may still be running.", file=sys.stderr)
        except (OSError, ValueError, RuntimeError, LookupError, subprocess.SubprocessError):
            lines.clear()
            print("Query failed. Check input, IAP and management access.", file=sys.stderr)
    return dict(status="VERIFIED", shell_closed=True)


def run(args, profile):
    if args.verb == "serve":
        raise ValueError("management transport only")
    if args.verb == "shell":
        if args.output != "text":
            raise ValueError("use ck query for JSON output")
        return shell(operator_profile.ssh(profile), profile.management_sha256)
    sql = statement(args)
    return submit(operator_profile.ssh(profile), profile.management_sha256, sql)
