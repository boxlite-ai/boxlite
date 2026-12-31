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
