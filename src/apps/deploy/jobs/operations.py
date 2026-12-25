"""Capacity and admission operations run under the shared release engine."""
from jobs import k8s_ops, runner_ops


ACTIONS = {**k8s_ops.ACTIONS, "runner": set(runner_ops.OPTIONS)}


def _adapter(request, client):
    component, action = request["component"], request["action"]
    if (request["environment"] != client.env or request["release_id"] != client.release_id
            or action not in ACTIONS.get(component, ())):
        raise ValueError("invalid operation scope")
    return runner_ops if component == "runner" else k8s_ops


def health(component, client):
    if component not in ACTIONS:
        raise ValueError("unknown workload")
    return runner_ops.pool(client) if component == "runner" else k8s_ops.health(component, client)


def preview(request, client):
    return _adapter(request, client).preview(request, client)


def execute(request, client, facts):
    return _adapter(request, client).execute(request, client, facts)


def reconcile(request, client, facts):
    """Read back an existing dispatch without retrying the original mutation."""
    return _adapter(request, client).reconcile(request, client, facts)
