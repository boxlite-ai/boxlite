"""Validate the adapter's synthetic requests against the installed Codex CLI."""

import json
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from jsonschema import Draft7Validator


def main():
    version = subprocess.check_output(["codex", "--version"], text=True).strip()
    if version != "codex-cli 0.177.4":
        raise SystemExit(f"Expected codex-cli 0.177.4, got {version}")
    with TemporaryDirectory() as work:
        output = Path(work) / "schemas"
        output.mkdir()
        subprocess.run(
            ["codex", "app-server", "generate-json-schema", "--out", str(output)], check=True
        )
        capture = Path(work) / "requests"
        capture.mkdir()
        subprocess.run(
            [sys.argv[1], "test:unit:rust", "FILTER=agents::codex",
             f"BOXLITE_CODEX_TEST_CAPTURE={capture}"],
            check=True,
        )
        for method in ("ThreadStart", "ThreadRead", "ThreadResume", "TurnStart", "TurnSteer", "TurnInterrupt", "ThreadList", "ThreadTurnsList", "ThreadItemsList"):
            name = method + "Params"
            schema = json.loads((output / "v2" / (name + ".json")).read_text())
            validator = Draft7Validator(schema)
            requests = list(capture.glob(f"{name}-*.json"))
            if not requests:
                raise SystemExit(f"No adapter requests captured for {name}")
            for request in requests:
                validator.validate(json.loads(request.read_text()))
            print(f"{name}: {len(requests)} requests validated")


if __name__ == "__main__":
    main()
