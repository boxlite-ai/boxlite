"""Run independent ultra work under one caller-owned environment lock."""
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextvars import copy_context
from graphlib import TopologicalSorter
import time


def dependencies(graph, selected, *, reverse=False):
    order = tuple(TopologicalSorter(graph).static_order())
    if not selected <= graph.keys():
        raise ValueError("unknown batch target")
    if reverse:
        return {k: {m for m in selected if k in graph[m]} for k in reversed(order) if k in selected}
    return {k: set(graph[k]) for k in order if k in selected}


def run(graph, work, workers):
    """Release successors immediately, even while unrelated jobs are still running."""
    if type(workers) is not int or not 1 <= workers <= 8:
        raise ValueError("expected 1 to 8 workers")
    if any(not set(deps) <= graph.keys() for deps in graph.values()):
        raise ValueError("missing batch prerequisite")
    pending = TopologicalSorter(graph)
    pending.prepare()
    started = time.monotonic_ns()
    results = {}

    def invoke(name):
        begin = time.monotonic_ns()
        result = work(name)
        return dict(result, start_us=(begin - started) // 1000,
                    elapsed_us=(time.monotonic_ns() - begin) // 1000)

    running = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        while pending.is_active():
            for name in pending.get_ready():
                blockers = sorted(k for k in graph[name] if results[k]["status"] != "VERIFIED")
                if blockers:
                    results[name] = dict(status="SKIPPED", blocked_by=blockers)
                    pending.done(name)
                else:
                    running[pool.submit(copy_context().run, invoke, name)] = name
            if running:
                done, _ = wait(running, return_when=FIRST_COMPLETED)
                for future in done:
                    name = running.pop(future)
                    results[name] = future.result()
                    pending.done(name)
    return {name: results[name] for name in graph}


def summary(results):
    for status in ("UNKNOWN", "FAILED", "BLOCKED", "SKIPPED"):
        for name, item in results.items():
            if item["status"] == status:
                return dict(status="BLOCKED" if status == "SKIPPED" else status, module=name)
    return dict(status="VERIFIED")
