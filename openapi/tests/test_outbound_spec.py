"""Validate the hosted outbound policy fields on the public wire contract."""

import unittest

from jsonschema import ValidationError

from test_agent_spec import SPEC, validate


class OutboundSpecTest(unittest.TestCase):
    def test_complete_outbound_create(self):
        for deny_rules in (None, [], ["example.com:443"]):
            with self.subTest(deny_rules=deny_rules):
                outbound = {"mode": "enabled", "allow_net": ["example.net:443"]}
                if deny_rules is not None:
                    outbound["deny_net"] = deny_rules
                validate("NetworkSpec", {"outbound": outbound})

    def test_complete_outbound_create_rejects_invalid_deny_rules(self):
        for deny_rules in (None, "example.com", ["example.com"] * 65):
            with self.subTest(deny_rules=deny_rules), self.assertRaises(ValidationError):
                validate("NetworkSpec", {"outbound": {"mode": "enabled", "deny_net": deny_rules}})

    def test_legacy_outbound_replacement_schema_stays_separate(self):
        legacy = SPEC["components"]["schemas"]["OutboundNetworkSpec"]
        self.assertNotIn("deny_net", legacy["properties"])
        validate("OutboundNetworkSpec", {"mode": "disabled", "allow_net": []})
