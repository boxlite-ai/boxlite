import os
import sys

if os.getenv("CP_TOOL_MANIFEST") and not any(
        sys.argv[i:i+2] in (["init", "ultra"], ["login", "ultra"]) for i in range(1, len(sys.argv))):
    from release import operator_profile
    try:
        operator_profile.configure()
    except (OSError, KeyError, TypeError, ValueError):
        sys.exit("Invalid local connection profile. Verify and reinitialize it.")

from cpctrl.cli import main

raise SystemExit(main())
