"""Check outbound rule arrays on both accepted network shapes."""
import unittest
from pathlib import Path

import yaml
from jsonschema import Draft202012Validator


class NetworkSpecTests(unittest.TestCase):
    def test_outbound_rule_arrays(self):
        spec = yaml.safe_load((Path(__file__).resolve().parents[1] / "box.openapi.yaml").read_text())
        rules = [f"host{i}.example" for i in range(65)]
        for schema, field in [
            ("NetworkSpec", "allow_net"),
            ("BoxOutboundNetwork", "allow_net"),
            ("BoxOutboundNetwork", "deny_net"),
            ("OutboundNetworkSpec", "allow_net"),
            ("OutboundNetworkSpec", "deny_net"),
        ]:
            with self.subTest(schema=schema, field=field):
                validator = Draft202012Validator(
                    {"$ref": f"#/components/schemas/{schema}", "components": spec["components"]}
                )
                rules_schema = "NetworkSpec" if schema == "NetworkSpec" else "OutboundRules"
                self.assertNotIn("maxItems", spec["components"]["schemas"][rules_schema]["properties"][field])
                validator.validate({"mode": "enabled", field: rules})
                self.assertFalse(validator.is_valid({"mode": "enabled", field: [*rules, None]}))
