"""Record only the outer SDK operation in an async call chain."""

from contextvars import ContextVar
from functools import wraps

_delegating = ContextVar("boxlite_delegating", default=False)


def record(owner, key):
    runtime = getattr(owner, "_runtime", owner)
    write = getattr(runtime, "_record_usage", None)
    if write is not None:
        write(key)


def usage(key):
    def decorate(method):
        @wraps(method)
        async def wrapped(self, *args, **kwargs):
            if key.endswith(".open") and getattr(self, "_started", False):
                return await method(self, *args, **kwargs)
            if _delegating.get():
                return await method(self, *args, **kwargs)
            token = _delegating.set(True)
            try:
                result = await method(self, *args, **kwargs)
                if result is not False:
                    record(self, key)
                return result
            finally:
                _delegating.reset(token)

        return wrapped

    return decorate
