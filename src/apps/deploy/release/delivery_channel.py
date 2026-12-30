"""A bounded duplex channel for the specific replacement authorized on this Mac."""
import json
import os
import select
import subprocess
import time

from release import candidate, candidate_delivery, plan


def _line(stream, deadline):
    data = bytearray()
    while len(data) <= 1024 * 1024:
        wait = deadline - time.monotonic()
        if wait <= 0 or not select.select([stream], [], [], wait)[0]:
            raise TimeoutError("release channel timeout")
        block = os.read(stream.fileno(), 16384)
        if not block:
            raise BrokenPipeError("missing release response")
        data.extend(block)
        if b"\n" in block:
            if data.count(b"\n") != 1 or not data.endswith(b"\n"):
                raise ValueError("overlapping delivery frames")
            return json.loads(data, object_pairs_hook=candidate.distinct)
    raise ValueError("oversized delivery frame")


def exchange(argv, directory, record):
    if not (record["component"] == "runner" and record["action"] == "deploy"
            and record["target"]["delegated"] is True and record["dispatched"] is True):
        raise ValueError("unexpected replacement channel")
    deadline = time.monotonic() + 1800
    with subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, bufsize=0) as proc:
        try:
            # One parallel insert, one label and one retirement per member.
            for _ in range(2 + 2 * len(record["target"]["retiring"])):
                message = _line(proc.stdout, deadline)
                if not isinstance(message, dict):
                    raise ValueError("invalid response")
                if "candidate_delivery" not in message:
                    proc.stdin.close()
                    code = proc.wait(timeout=min(10, max(0, deadline - time.monotonic())))
                    if proc.stdout.read(1):
                        raise ValueError("unexpected trailing response")
                    return code, message
                if set(message) != {"candidate_delivery"}:
                    raise ValueError("ambiguous delivery frame")
                ack = candidate_delivery.handle(message["candidate_delivery"], directory, record)
                reply = plan.canonical(ack) + b"\n"
                if proc.stdin.write(reply) != len(reply):
                    raise BrokenPipeError("incomplete delivery acknowledgment")
            raise ValueError("excess delivery frames")
        finally:
            if proc.poll() is None:
                proc.kill()
