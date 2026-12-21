"""Published samples are append-only. New versions live beside the old ones."""

import os
from pathlib import Path
import re
import subprocess
import sys

samples = Path("apps/control-plane/contracts/tests/fixtures")
if not samples.is_dir() or not any(p.is_file() for p in samples.rglob("*")):
    sys.exit(f"No contract fixtures under {samples}")

base = os.environ.get("CP_BASE_SHA", "")
if base and base != "0" * 40:
    if not re.fullmatch("[a-f0-9]{40}", base):
        sys.exit("CP_BASE_SHA must be a full commit ID")
    # Compare the working tree too, so the same command can guard local edits.
    subprocess.run(["git", "diff", "--exit-code", "--no-renames", "--diff-filter=MDT",
                    "--name-status", base, "--", str(samples)], check=True)
    print(f"Checked retained fixtures against {base}")
else:
    print("No prior baseline selected. Running the current fixture suite.")

result = subprocess.run(["make", "cp-test", "CRATE=cp-contracts", "CP_TEST_ARGS="],
                        stdout=subprocess.PIPE, text=True)
print(result.stdout, end="")
result.check_returncode()
if not re.search(r"test result: ok\. [1-9][0-9]* passed", result.stdout):
    sys.exit("No contract tests ran")
