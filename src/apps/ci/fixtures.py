"""Published samples are append-only. New versions live beside the old ones."""

import os
from pathlib import Path
import re
import subprocess
import sys

samples = Path("src/apps/crates/contracts/tests/fixtures")
previous = Path("apps/control-plane/contracts/tests/fixtures")
if not samples.is_dir() or not any(p.is_file() for p in samples.rglob("*")):
    sys.exit(f"No contract fixtures under {samples}")

base = os.environ.get("CP_BASE_SHA", "")
if base and base != "0" * 40:
    if not re.fullmatch("[a-f0-9]{40}", base):
        sys.exit("CP_BASE_SHA must be a full commit ID")
    # The first Cloud workspace commit has a baseline under the old prefix.
    # Compare by relative path so the move cannot hide a changed or missing fixture.
    entries = subprocess.check_output(["git", "ls-tree", "-rz", base, "--", previous, samples])
    for entry in entries.split(b"\0"):
        if not entry:
            continue
        info, name = entry.split(b"\t", 1)
        mode, kind, blob = info.split()
        source = Path(os.fsdecode(name))
        target = samples / source.relative_to(previous) if source.is_relative_to(previous) else source
        if (kind != b"blob" or not target.is_file() or target.is_symlink()
                or (target.stat().st_mode ^ int(mode, 8)) & 0o100
                or target.read_bytes() != subprocess.check_output(["git", "cat-file", "blob", blob])):
            sys.exit(f"Missing or modified published fixture: {target}")
    print(f"Checked retained fixtures against {base}")
else:
    print("No prior baseline selected. Running the current fixture suite.")

result = subprocess.run(["make", "cp-test", "CRATE=cp-contracts", "CP_TEST_ARGS="],
                        stdout=subprocess.PIPE, text=True)
print(result.stdout, end="")
result.check_returncode()
if not re.search(r"test result: ok\. [1-9][0-9]* passed", result.stdout):
    sys.exit("No contract tests ran")
