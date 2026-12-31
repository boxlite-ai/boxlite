"""Check outbound rule arrays on both accepted network shapes."""
import unittest
from pathlib import Path

import yaml
from jsonschema import Draft202012Validator


class NetworkSpecTests(unittest.TestCase):
    def test_outbound_rule_arrays(self):
        spec = yaml.safe_load((Path(__file__).resolve().parents[1] / "box.openapi.yaml").read_text())
        schemas = spec["components"]["schemas"]
        for schema, field in [
            ("NetworkSpec", "allow_net"),
            ("OutboundNetworkSpec", "allow_net"),
            ("OutboundNetworkSpec", "deny_net"),
        ]:
            with self.subTest(schema=schema, field=field):
                validator = Draft202012Validator(schemas[schema]["properties"][field])
                rules = [f"host{i}.example" for i in range(65)]
                validator.validate(rules)
                self.assertNotIn("maxItems", validator.schema)
                self.assertFalse(validator.is_valid([*rules, None]))

    def test_network_rate_limit_exposes_only_the_two_public_caps(self):
        spec = yaml.safe_load((Path(__file__).resolve().parents[1] / "box.openapi.yaml").read_text())
        schemas = spec["components"]["schemas"]
        ref = {"$ref": "#/components/schemas/NetworkRateLimit"}
        self.assertEqual(schemas["CreateBoxAdvancedOptions"]["properties"]["network_rate_limit"], ref)
        self.assertEqual(schemas["Box"]["properties"]["network_rate_limit"], ref)

        rate_limit = schemas["NetworkRateLimit"]
        self.assertEqual(sorted(rate_limit["properties"]), ["rx_kbps", "tx_kbps"])
        validator = Draft202012Validator(rate_limit)
        validator.validate({"tx_kbps": 20000, "rx_kbps": 200000})
        validator.validate({"tx_kbps": 0})
        validator.validate({})
        self.assertFalse(validator.is_valid({"tx_kbps": -1}))
        self.assertFalse(validator.is_valid({"tx_kbps": 1.5}))
        self.assertFalse(validator.is_valid({"tx_kbps": 368934881474192}))
        for field in (
            "tx_burst_bytes",
            "rx_burst_bytes",
            "tx_pps",
            "rx_pps",
            "max_active_connections",
            "max_new_cps",
            "cps_burst",
            "txBurstBytes",
            "rxBurstBytes",
            "txPps",
            "rxPps",
            "maxActiveConnections",
            "maxNewCps",
            "cpsBurst",
        ):
            for value in (0, 5242880):
                with self.subTest(field=field, value=value):
                    self.assertFalse(validator.is_valid({"tx_kbps": 1000, field: value}))
