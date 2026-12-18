"""Validate Cloud binding and registry examples against the published schemas."""

import unittest
from pathlib import Path

import jsonschema
import yaml


ROOT = Path(__file__).resolve().parents[1]
BOX = yaml.safe_load((ROOT / "box.openapi.yaml").read_text())
ADMIN = yaml.safe_load((ROOT / "admin.openapi.yaml").read_text())


def validator(spec, schema):
    return jsonschema.Draft202012Validator({"components": spec["components"], **schema})


class ManagedProxySpecTests(unittest.TestCase):
    def test_binding_and_rules_are_disjoint(self):
        route = BOX["paths"]["/{prefix}/boxes/{box_id}/network/outbound"]
        self.assertNotIn("get", route)
        put = route["put"]
        body = validator(BOX, put["requestBody"]["content"]["application/json"]["schema"])
        body.validate({"mode": "enabled", "udp": "proxy"})
        body.validate({"mode": "disabled", "udp": "blocked"})
        self.assertFalse(body.is_valid({"mode": "disabled", "udp": "proxy"}))
        self.assertFalse(body.is_valid({"mode": "enabled", "udp": "direct"}))
        self.assertFalse(body.is_valid({"proxy": "corp", "udp": "proxy"}))
        for data in ({"mode": "enabled"}, {"proxy": "corp-1"}, {"proxy": None}):
            body.validate(data)
        for data in ({}, {"proxy": ""}, {"proxy": "Corp"}, {"proxy": "a" * 64},
                     {"mode": "enabled", "proxy": "corp"}, {"proxy": None, "allow_net": []}):
            with self.subTest(body=data):
                self.assertFalse(body.is_valid(data))
        response = validator(BOX, put["responses"]["200"]["content"]["application/json"]["schema"])
        response.validate({"mode": "enabled", "allow_net": ["example.org"], "proxy": None})

    def test_create_omits_unbound_selection_and_keeps_flat_network(self):
        network = validator(BOX, BOX["components"]["schemas"]["NetworkSpec"])
        network.validate({"mode": "enabled"})
        network.validate({"outbound": {"mode": "enabled", "proxy": "corp", "udp": "proxy"}})
        self.assertFalse(network.is_valid({"outbound": {"mode": "enabled", "udp": "proxy"}}))
        self.assertFalse(network.is_valid({"outbound": {"mode": "disabled", "proxy": "corp", "udp": "proxy"}}))
        network.validate({"outbound": {"mode": "enabled", "proxy": "corp"}})
        self.assertFalse(network.is_valid({"outbound": {"mode": "enabled", "proxy": None}}))

    def test_registry_credentials_are_write_only(self):
        for prefix in ("", "/{prefix}"):
            collection = ADMIN["paths"][prefix + "/proxies"]
            detail = ADMIN["paths"][prefix + "/proxies/{name}"]
            self.assertEqual(set(collection) - {"parameters"}, {"get", "post"})
            self.assertEqual(set(detail) - {"parameters"}, {"get", "patch", "delete"})
            result = validator(ADMIN, detail["get"]["responses"]["200"]["content"]["application/json"]["schema"])
            version = dict(registration_id="4071a5f8-fa8d-436e-a628-2f69c0ef491a", revision=1)
            registration = dict(name="corp", url="https://proxy.example", credential_configured=True, **version)
            patch = validator(ADMIN, detail["patch"]["requestBody"]["content"]["application/json"]["schema"])
            replacement = dict(credential={"username": "u", "password": "p"})
            create = validator(ADMIN, collection["post"]["requestBody"]["content"]["application/json"]["schema"])
            for fields in ({}, {"credential": None}, replacement):
                create.validate({"name": "corp", "url": "https://proxy.example", **fields})
            self.assertFalse(create.is_valid({"name": "corp", "url": "https://proxy.example", "credential": {}}))
            for body in ({}, {"credential": None}, {**replacement, **version}):
                patch.validate(body)
            for body in (replacement, version, {**version, "credential": None}, {**replacement, **version, "revision": 0}):
                self.assertFalse(patch.is_valid(body))
            self.assertIn("204", detail["patch"]["responses"])
            result.validate(registration)
            self.assertFalse(result.is_valid({**registration, "credential": {"username": "u", "password": "p"}}))
