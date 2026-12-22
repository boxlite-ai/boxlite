"""Run standalone examples against this project's verified loopback endpoints."""
import json
import os
import subprocess
import sys

from run import Project, STATE, read_endpoints

if not STATE.exists():
    sys.exit("Start an isolated project with make cp-local-up first")
project = Project(**json.loads(STATE.read_text()))
env = {k:v for k,v in os.environ.items() if not k.startswith(
    ("CP_", "GOOGLE_", "GCP_", "CLOUDSDK_", "OTEL_", "PUBSUB_"))}
env.update(read_endpoints(project.settings))
env.update(GOOGLE_APPLICATION_CREDENTIALS=os.devnull, NO_PROXY="127.0.0.1,localhost,::1",
           no_proxy="127.0.0.1,localhost,::1")
sys.exit(subprocess.call(sys.argv[1:],env=env))
