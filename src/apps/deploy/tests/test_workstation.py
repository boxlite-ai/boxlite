"""Exercise the Mac boundary and GCP responses without reading real credentials."""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import patch
from urllib.error import HTTPError

from ci import privacy
from cpctrl import cli, workstation as mac
from infra import isolation, run
from release import engine, plan

PROJECT = "example-ultra"
EMAIL = "person@example.invalid"
TOOL = dict(commit="a" * 40, sha256="b" * 64, python="3.12")


class Mac(TestCase):
    def setUp(self):
        home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(patch.dict(os.environ, dict(
            HOME=str(home), CP_ULTRA_PROJECT=PROJECT, CP_OPS_COMMIT=TOOL["commit"],
            CP_OPS_PYTHON=TOOL["python"], CP_OPS_SHA256=TOOL["sha256"]), clear=True))
        self.enterContext(patch.object(plan, "TRUST", home / "managed"))
        self.enterContext(patch.object(mac.sys, "platform", "darwin"))
        self.config = dict(core=dict(account=EMAIL, project=PROJECT))
        self.auth = self.enterContext(patch.object(subprocess, "check_output",
                                                   side_effect=lambda *a, **kw: json.dumps(self.config)))
        self.path = mac.private(home / ".boxlite-cpctrl") / "operator.json"
        self.path.write_text(json.dumps(mac.binding(EMAIL, TOOL)))
        self.path.chmod(0o600)
        self.token = self.enterContext(patch("release.runner_clients.access_token", return_value="ephemeral"))
        self.http = self.enterContext(patch("release.runner_clients.request", side_effect=self.google))
        self.forbidden = set()
        self.deleted = set()
        self.usage = 6
        self.deny_create = False

    def invoke(self, *args):
        stream = io.StringIO()
        with contextlib.redirect_stdout(stream):
            code = cli.main(["--local-ultra", "--output", "json", *args])
        self.assertNotIn(EMAIL, stream.getvalue())
        self.assertNotIn(PROJECT, stream.getvalue())
        self.assertIsNone(isolation.workstation.get())
        self.assertNotIn("CLOUDSDK_CORE_ACCOUNT", os.environ)
        return code, json.loads(stream.getvalue())

    def google(self, url, token, *, method="GET", **kwargs):
        self.assertIn("/projects/" + PROJECT, url)
        self.assertEqual(token, "ephemeral")
        if method != "GET":
            self.assertEqual(method, "POST")
            self.assertTrue(url.endswith(":testIamPermissions"))
            return dict(permissions=[p for p in kwargs["body"]["permissions"]
                                     if not self.deny_create or not p.endswith(".create")])
        name = url.split("/")[-1]
        if name in self.forbidden:
            raise HTTPError(url, 403, "forbidden", None, None)
        if name in self.deleted:
            return None
        if name == PROJECT:
            return dict(projectId=PROJECT, lifecycleState="ACTIVE")
        if name == mac.REGION:
            return dict(name=name, quotas=[dict(metric="INSTANCES", limit=10, usage=self.usage)])
        if name == "ultra":
            return dict(name=name, id="123", status="RUNNING",
                        network=f"projects/{PROJECT}/global/networks/ultra" if "clusters" in url else
                                f"https://compute.googleapis.com/compute/v1/projects/{PROJECT}/global/networks/ultra")
        self.assertIn("/serviceAccounts/ultra-", url)
        return dict(email=name)

    def test_verified_requires_all_six_identities_and_capacity(self):
        code, data = self.invoke("preflight")
        self.assertEqual(code, 0)
        self.assertEqual(len(data["read_us"]), 12)
        self.assertEqual(len(data["project_permissions"]["checked"]), 12)
        self.assertEqual(data["missing"], [])
        self.assertEqual(self.http.call_count, 12)
        self.assertTrue(all(data["checks"].values()))

    def test_incomplete_permissions_absent_disabled_or_forbidden_resources(self):
        self.deny_create = True
        self.deleted.add("ultra")
        self.forbidden.add("ultra-network" + isolation.DOMAIN)
        self.usage = 7
        code, data = self.invoke("preflight")
        self.assertEqual(code, 3)
        self.assertEqual(data["denied"], ["provider-network"])
        self.assertEqual(set(data["missing"]), {"network", "subnet", "gke", "quota", "provider-network", "permissions"})
        self.assertEqual(len(data["project_permissions"]["not_confirmed"]), 4)

    def test_invalid_quota_expired_credentials_and_timeout_stop(self):
        for value in (float("nan"), True, -1, "0", None):
            self.usage = value
            self.assertIn("quota", self.invoke("preflight")[1]["missing"])
        for error in (HTTPError("https://example.invalid", 401, EMAIL, None, None), TimeoutError(EMAIL)):
            self.http.reset_mock()
            self.http.side_effect = error
            self.assertEqual(self.invoke("preflight")[0], 3)
            self.assertEqual(self.http.call_count, 1)

    def test_never_dispatch_mutations(self):
        for args in (["apply", "x", "--reason", "test"], ["resume", "x", "--reason", "test"],
                     ["plan", "gke", "apply"], ["plan", "runner", "scale", "--count", "2"],
                     ["--region", "us-west1", "preflight"]):
            self.assertEqual(self.invoke(*args)[0], 3)
        self.auth.assert_not_called()
        self.http.assert_not_called()
        ctx = mac.Workstation.open("ultra", mac.REGION)
        self.assertFalse(hasattr(engine.new_client(ctx, "x"), "scaler"))
        with self.assertRaises(ValueError):
            engine.apply(ctx, "x", "y", "test")
        with self.assertRaises(ValueError):
            ctx.approve()

    def test_binding_and_credential_overrides(self):
        for key in ("CI", "CP_INFRA_IDENTITY", "CP_GCP_PROJECT", "CP_REGION", "CLOUDSDK_CONFIG",
                    "GOOGLE_APPLICATION_CREDENTIALS", "PULUMI_BACKEND_URL", "CP_OPS_SHA256"):
            with patch.dict(os.environ, {key: "f"*64}):
                self.assertEqual(self.invoke("preflight")[0], 3)
        for key in ("project", "account"):
            with patch.dict(self.config["core"], {key: "changed@example.invalid"}):
                self.assertEqual(self.invoke("preflight")[0], 3)
        self.path.chmod(0o644)
        self.assertEqual(self.invoke("preflight")[0], 3)
        self.path.rename(self.path.with_suffix(".old"))
        self.path.symlink_to(self.path.with_suffix(".old"))
        self.assertEqual(self.invoke("preflight")[0], 3)
        self.http.assert_not_called()

    def test_empty_backend_is_discarded_and_no_shared_stack_is_used(self):
        commands = []
        def pulumi(command, **kwargs):
            commands.append(command[1])
            backend = os.environ["PULUMI_BACKEND_URL"]
            self.assertTrue(backend.startswith("file:///"))
            self.backend = Path(backend[7:])
            self.assertTrue(self.backend.exists())
            self.assertIn("organization/cp-network/ultra", command)
            self.assertNotIn("ephemeral", command)
            self.assertIs(kwargs["stderr"], subprocess.PIPE)
            steps = [dict(op="create", urn="urn:pulumi:ultra::cp-network::gcp:compute/network:Network::network",
                          newState=dict(inputs=dict(project=PROJECT, name="ultra")))]
            return subprocess.CompletedProcess(command, 0, json.dumps(dict(steps=steps, changeSummary={"create": 1})))
        with patch("release.dispatch.source", return_value=("d"*40, "c"*64)), \
                patch.object(Path, "cwd", return_value=self.path.parent), \
                patch.dict(os.environ, CP_OPS_ISOLATED="1"), patch("subprocess.run", side_effect=pulumi):
            code, result = self.invoke("plan", "network", "apply", "--options", '{"bootstrap":true}')
            self.assertEqual(code, 0, result)
            self.assertFalse(result["executable"])
            self.assertFalse(self.backend.exists())
            self.assertEqual(commands, ["stack", "preview"])
            self.assertNotIn("GOOGLE_OAUTH_ACCESS_TOKEN", os.environ)

    def test_inner_guard_refuses_up_even_if_called_directly(self):
        mac.Workstation.open("ultra", mac.REGION)
        self.addCleanup(isolation.workstation.reset, isolation.workstation.set(EMAIL))
        with patch.dict(os.environ, PULUMI_BACKEND_URL="file:///tmp"), patch("subprocess.run") as call:
            for args in (["up"], ["destroy"], ["stack", "output"], ["refresh"]):
                with self.assertRaises(ValueError):
                    run.cli("ultra", "network", args)
            call.assert_not_called()


class Privacy(TestCase):
    def test_email_trailers_and_service_accounts(self):
        bot = b"automation@users.noreply.github.com"
        user = EMAIL.encode()
        privacy.metadata(bot, bot, b"test")
        for fields in ((bot, user, b""), (user, bot, b""), (bot, bot, b"Co-authored-by: <"+user+b">")):
            with self.assertRaises(ValueError):
                privacy.metadata(*fields)
        with self.assertRaises(ValueError):
            privacy.inspect(b"worker@" + b"private-test.iam.gserviceaccount.com")
        with patch.object(privacy, "private_values", return_value=[b"restricted"]):
            with self.assertRaises(ValueError):
                privacy.patch(b"+restricted")
            privacy.patch(b"-restricted")

    def test_errors_and_nested_fields_never_echo_secrets(self):
        with contextlib.redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit):
            cli.main(["--env", EMAIL, "status"])
        self.assertNotIn(EMAIL, stderr.getvalue())
        for value in (EMAIL, PROJECT, "Bearer abc", "ya29." + "a"*40):
            self.assertNotIn(value, json.dumps(plan.sanitize({value: ["a", value]})))
