"""Shared startup code embedded in both Mac cpctrl launchers."""
from pathlib import Path
import sys


# Read the caller's PATH at launch. Both launchers change directories, so
# empty and relative entries would resolve against a different checkout.
PATH_SETUP = f"""\
preferred = {str(Path(sys.executable).parent)!r} + ':/opt/homebrew/bin:/opt/homebrew/share/google-cloud-sdk/bin:/usr/local/bin:/usr/bin:/bin'
fallback = os.environ.get('PATH', '').split(os.pathsep)
os.environ['PATH'] = os.pathsep.join([preferred, *(p for p in fallback if os.path.isabs(p))])
"""
