"""Verify original registration identity on both Cloud routes."""
import unittest
from pathlib import Path

import yaml
from jsonschema import Draft202012Validator


class ProxyContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.spec = yaml.safe_load(
            (Path(__file__).resolve().parents[1] / "admin.openapi.yaml").read_text()
        )

    def test_remove_uses_original_id(self):
        for path in ("/proxies/{name}", "/{prefix}/proxies/{name}"):
            with self.subTest(path=path):
                operation = self.spec["paths"][path]["delete"]
                parameters = []
                for parameter in operation.get("parameters", []):
                    if "$ref" in parameter:
                        key = parameter["$ref"].split("/")[-1]
                        parameter = self.spec["components"]["parameters"][key]
                    if parameter["in"] == "query" and parameter["name"] == "registration_id":
                        parameters.append(parameter)
                self.assertEqual(len(parameters), 1)
                self.assertTrue(parameters[0]["required"])
                self.assertEqual(parameters[0]["schema"]["format"], "uuid")

    def test_patch_uses_original_id(self):
        validator = Draft202012Validator({
            "$ref": "#/components/schemas/UpdateOutboundProxy",
            "components": self.spec["components"],
        })
        identity = {"registration_id": "4071a5f8-fa8d-436e-a628-2f69c0ef491a"}
        login = {"credential": {"username": "example", "password": "placeholder"}}
        url = {"url": "https://proxy.example"}
        for patch in (url, {"credential": None}, {**url, **login}):
            with self.subTest(fields=list(patch)):
                self.assertFalse(validator.is_valid(patch))
                validator.validate({**identity, **patch})
        self.assertFalse(validator.is_valid({**identity, **login}))
