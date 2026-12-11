# SPDX-License-Identifier: AGPL-3.0-only
"""Print the workspace version from stdin, checking an expected release version when supplied."""

import re
import sys
import tomllib

try:
    version = tomllib.load(sys.stdin.buffer)["workspace"]["package"]["version"]
except (KeyError, TypeError, UnicodeDecodeError, tomllib.TOMLDecodeError):
    sys.exit("Expected a valid Cargo.toml declaring workspace.package.version")

if not isinstance(version, str) or not re.fullmatch(r"[0-9][a-zA-Z0-9.+-]*", version):
    sys.exit("Expected a workspace.package.version suitable for an archive name")

if len(sys.argv) > 1 and sys.argv[1] and version != sys.argv[1]:
    sys.exit(f"Expected workspace.package.version {sys.argv[1]!r}, got {version!r}")

print(version)
