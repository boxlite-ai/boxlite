"""Exercise the SSH pipe protocol using a subprocess with no network."""
import sys
from unittest import TestCase
from unittest.mock import patch

from release import delivery_channel as channel


class Channel(TestCase):
    record = dict(component="runner", action="deploy", target=dict(delegated=True, retiring=["a", "b"]),
                  dispatched=True)

    def test_ack_only_after_verified_frame_and_single_terminal_response(self):
        script = """
import json, sys
print(json.dumps({'candidate_delivery': {'verb': 'insert'}}), flush=True)
assert json.loads(sys.stdin.readline()) == {'accepted':'digest'}
print(json.dumps({'status':'ACCEPTED'}), flush=True)
sys.exit(6)
"""
        with patch.object(channel.candidate_delivery, "handle", return_value=dict(accepted="digest")) as handle:
            code, message = channel.exchange([sys.executable, "-IBc", script], None, self.record)
            self.assertEqual((code, message), (6, {"status": "ACCEPTED"}))
            handle.assert_called_once_with({"verb": "insert"}, None, self.record)

    def test_ambiguous_or_partial_frame_is_never_accepted(self):
        with patch.object(channel.candidate_delivery, "handle") as handle:
            for line in ('{"candidate_delivery":{},"status":"VERIFIED"}\n', '{"candidate_delivery":{}'):
                with self.assertRaises((ValueError, BrokenPipeError)):
                    channel.exchange([sys.executable, "-IBc", f"print({line!r}, end='')"], None, self.record)
            handle.assert_not_called()
