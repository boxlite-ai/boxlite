# SPDX-License-Identifier: AGPL-3.0-only
"""Compare the expected release version with a Cargo manifest on stdin."""

import sys
import tomllib

try:
    version = tomllib.load(sys.stdin.buffer)["workspace"]["package"]["version"]
except (KeyError, TypeError, UnicodeDecodeError, tomllib.TOMLDecodeError):
    sys.exit("Expected a valid Cargo.toml declaring workspace.package.version")

if version != sys.argv[1]:
    sys.exit(f"Expected workspace.package.version {sys.argv[1]!r}, got {version!r}")
