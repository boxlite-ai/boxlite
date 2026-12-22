"""Bounded teardown for Boxes owned by a single E2E case."""

import asyncio

from boxlite import errors

_TRANSIENT = (errors.NetworkError, errors.UpstreamUnavailableError, errors.TimeoutError, TimeoutError)


async def _request_removal(rt, box_id):
    try:
        await rt.remove(box_id, force=True)
    except (errors.InvalidStateError, errors.InvalidArgumentError) as error:
        message = str(error)
        if isinstance(error, errors.InvalidStateError) and message.endswith(
            f"Box {box_id} is being deleted"
        ):
            return True
        # Older deployments report a pending state change as invalid_argument.
        if "state change in progress" in message.lower():
            return False
        raise
    except errors.NotFoundError:
        # A concurrent delete may have won. Confirm absence through get_info.
        return True
    return True


async def remove_box(rt, key, *, timeout=30):
    """Resolve a test name once. Deletion can release the name before the ID."""
    accepted = False
    failures = 0
    deadline = asyncio.timeout(timeout)
    try:
        async with deadline:
            while True:
                try:
                    info = await rt.get_info(key)
                    if info is None:
                        return
                    key = info.id
                    if not accepted:
                        accepted = await _request_removal(rt, key)
                except errors.NotFoundError:
                    return
                except _TRANSIENT as error:
                    failures += 1
                    if failures >= 3:
                        error.add_note(f"Box {key} cleanup exhausted its retry budget")
                        raise
                await asyncio.sleep(0.2)
    except TimeoutError as error:
        if not deadline.expired():
            raise
        raise AssertionError(f"Box {key} was not removed within {timeout}s") from error
