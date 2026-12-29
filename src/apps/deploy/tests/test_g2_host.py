"""Offline tests for the ultra management host, including failure boundaries."""
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

from management import host, install


class ManagementHost(unittest.TestCase):
    def setUp(self):
        self.temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        receipt = self.temp / "management" / "receipt.json"
        receipt.parent.mkdir()
        self.vm = m = host.Host("example-ultra", "us-east5-a", str(uuid.uuid4()), receipt)
        self.calls = self.enterContext(patch.object(host, "cloud", side_effect=self.service))
        network = "https://compute.googleapis.com/compute/v1/projects/example-ultra/global/networks/ultra"
        subnet = network.replace("global/networks", "regions/us-east5/subnetworks")
        self.nic = dict(networkIP="10.110.0.12", subnetwork=subnet)
        link = network.replace("global/networks/ultra", "zones/us-east5-a/")
        self.work = dict(id="12", name=host.WORK, sizeGb="80", type=link + "diskTypes/pd-balanced",
                         users=[link + "instances/" + host.HOST])
        self.machine = dict(id="10", description=m.description, machineType="zones/test/machineTypes/e2-standard-2",
                            networkInterfaces=[self.nic], serviceAccounts=[dict(email=m.identity)],
                            disks=[dict(boot=True, source=link + "disks/" + host.HOST, autoDelete=False),
                                   dict(boot=False, source=link + "disks/" + host.WORK, autoDelete=False,
                                        type="PERSISTENT", deviceName=host.WORK, mode="READ_WRITE")],
                            metadata=dict(items=[dict(key=k, value="TRUE") for k in ("enable-oslogin",
                                                                                      "block-project-ssh-keys")]))
        self.machine["metadata"]["items"].append(dict(key="cp-pack-generation", value=m.generation))
        self.responses = {
            "networks": dict(id="1", name="ultra", description=m.description, selfLink=network),
            "subnets": dict(id="2", network=network, selfLink=subnet, privateIpGoogleAccess=True,
                            ipCidrRange="10.110.0.0/16"),
            "instances": self.machine,
            "firewall-rules": dict(id="8", description=m.description, network=network,
                                   targetServiceAccounts=[m.identity], sourceRanges=[host.IAP],
                                   allowed=[dict(IPProtocol="tcp", ports=["22"])]),
            "images": dict(id="7", status="READY"),
            "disks": dict(id="11", sizeGb="20", sourceImageId="7"),
            "service-accounts": dict(uniqueId="4", email=m.identity, description=m.description),
            "projects": dict(projectNumber="42"),
        }

    def service(self, *args):
        if args[:4] == ("compute", "disks", "describe", host.WORK):
            return self.work
        if args[:3] == ("compute", "instances", "delete"):
            self.work["users"] = []
        if "describe" in args:
            return self.responses[args[args.index("describe") - 1]]

    def create(self):
        self.vm.check_network()
        self.vm.identity_create()
        self.vm.create("ubuntu-2404-noble-amd64-v20260101", "7")

    def test_no_implicit_cloud_access(self):
        project = ["host.py", "identity", "--zone", self.vm.zone, "--generation", self.vm.generation]
        with patch.object(sys, "argv", project), patch.object(sys, "stdout", io.StringIO()):
            host.main()
        self.calls.assert_not_called()
        with self.assertRaises(ValueError):
            host.Host(self.vm.project, "other", self.vm.generation, self.vm.receipt)

    def test_pinned_creation_private_iap_only(self):
        self.create()
        self.vm.verify()
        self.vm.delegate()
        self.vm.operator("operator@example.invalid")
        with patch.object(host, "tunnel") as tunnel:
            self.vm.access("operator@example.invalid")
        tunnel.assert_called_once_with("42", self.vm.zone, self.machine, "user:operator@example.invalid")
        commands = [call.args for call in self.calls.call_args_list]
        create, = [c for c in commands if c[:3] == ("compute", "instances", "create")]
        for opt in ("--subnet=ultra", "--no-address", "--machine-type=e2-standard-2", "--boot-disk-size=20GB",
                    "--create-disk=name=ultra-management-work,device-name=ultra-management-work,"
                    "size=80GB,type=pd-balanced,auto-delete=no",
                    "--service-account=" + self.vm.identity, "--no-boot-disk-auto-delete"):
            self.assertIn(opt, create)
        rule, = [c for c in commands if c[:3] == ("compute", "firewall-rules", "create")]
        self.assertIn("--source-ranges=" + host.IAP, rule)
        self.assertIn("--allow=tcp:22", rule)
        self.assertFalse(any(c[0] == "projects" and c[1] != "describe" for c in commands))
        self.assertNotIn("operator@", self.vm.receipt.read_text())

    def test_legacy_receipt_only_recognizes_original_single_disk(self):
        self.create()
        self.vm.data.pop("machine_type")
        self.vm.data.pop("work_disk")
        self.vm.save()
        legacy = host.Host(self.vm.project, self.vm.zone, self.vm.generation, self.vm.receipt)
        legacy.check_network()
        self.machine["machineType"] = "zones/test/machineTypes/e2-small"
        with self.assertRaises(ValueError):
            legacy.verify()
        self.machine["disks"].pop()
        self.machine["metadata"]["items"].pop()
        self.mac_owner()
        legacy.delete(None, before_handoff=True)
        self.assertEqual([c.args[3] for c in self.calls.call_args_list if "delete" in c.args],
                         [host.HOST, host.HOST, host.RULE])

    def test_work_disk_mismatch_or_unknown_deletion_stops_cleanup(self):
        self.create()
        self.mac_owner()
        for patch_data in ({"id": "999"}, {"sizeGb": "90"}, {"sourceImageId": "9"}, {"users": []}):
            with patch.dict(self.work, patch_data), self.assertRaises(ValueError):
                self.vm.delete(None, before_handoff=True)
        with patch.dict(self.machine["disks"][1], autoDelete=True), self.assertRaises(ValueError):
            self.vm.delete(None, before_handoff=True)
        self.assertFalse(any("delete" in c.args for c in self.calls.call_args_list))
        self.calls.side_effect = lambda *a: self.service(*a) if a[:4] != (
            "compute", "disks", "delete", host.WORK) else self.fail_unknown()
        with self.assertRaises(subprocess.TimeoutExpired):
            self.vm.delete(None, before_handoff=True)
        with self.assertRaises(ValueError):
            self.vm.delete(None, before_handoff=True)
        self.assertEqual([c.args[3] for c in self.calls.call_args_list if "delete" in c.args],
                         [host.HOST, host.WORK])
        self.assertEqual(self.vm.data["deleting"], "work_disk")

    def test_replaced_work_disk_after_detach_is_retained(self):
        self.create()
        self.mac_owner()
        def changed_after_detach(*args):
            result = self.service(*args)
            if args[:3] == ("compute", "instances", "delete"):
                self.work["id"] = "13"
            return result
        self.calls.side_effect = changed_after_detach
        with self.assertRaises(ValueError):
            self.vm.delete(None, before_handoff=True)
        self.assertEqual([c.args[1] for c in self.calls.call_args_list if "delete" in c.args], ["instances"])

    def test_iap_cas_is_instance_and_ssh_scoped(self):
        opener = Mock()

        def send(req, **kwargs):
            self.assertIn("/zones/us-east5-a/instances/10:", req.full_url)
            if req.full_url.endswith(":getIamPolicy"):
                return io.BytesIO(b'{"etag":"old"}')
            doc = json.loads(req.data)["policy"]
            self.assertEqual(doc["etag"], "old")
            self.assertEqual(doc["version"], 3)
            binding, = doc["bindings"]
            self.assertEqual(binding["role"], "roles/iap.tunnelResourceAccessor")
            self.assertEqual(binding["condition"]["expression"], 'destination.ip == "10.110.0.12" && destination.port == 22')
            return io.BytesIO(json.dumps(doc).encode())
        opener.open.side_effect = send
        with patch.object(host, "build_opener", return_value=opener), patch.object(
                subprocess, "check_output", return_value=b"test-only"):
            host.tunnel("42", self.vm.zone, self.machine, "user:operator@example.invalid")
        self.assertEqual(opener.open.call_count, 2)

    def test_foreign_ownership_and_unknown_inserts(self):
        m = self.vm
        self.responses["networks"]["description"] = "foreign"
        with self.assertRaises(ValueError):
            m.check_network()
        self.responses["networks"]["description"] = m.description
        m.check_network()
        m.identity_create()
        self.calls.side_effect = lambda *a: self.service(*a) if a[:3] != (
            "compute", "instances", "create") else self.fail_unknown()
        for error in (subprocess.TimeoutExpired, ValueError):
            with self.assertRaises(error):
                m.create("ubuntu-2404-noble-amd64-v20260101", "7")
        self.assertEqual(sum(call.args[:3] == ("compute", "instances", "create")
                             for call in self.calls.call_args_list), 1)

    def fail_unknown(self):
        raise subprocess.TimeoutExpired("create", 30)

    def mac_owner(self, **kwargs):
        owner = self.temp / "ultra/iam/environment.json"
        owner.parent.mkdir(parents=True, exist_ok=True)
        (owner.parent / "core.lock").touch()
        owner.write_text(json.dumps(dict(environment="ultra", project=self.vm.project, region=host.REGION,
                                        id=self.vm.generation, phase="ready", stacks={"network": {"phase": "ready"}},
                                        **kwargs)))
        return owner

    def test_abort_requires_idle_mac_owner_before_export(self):
        self.create()
        owner = self.mac_owner(delegated={})
        with self.assertRaises(ValueError):
            self.vm.delete(None, before_handoff=True)
        self.mac_owner()
        active = owner.parent / "active.json"
        active.touch()
        with self.assertRaises(ValueError):
            self.vm.delete(None, before_handoff=True)
        active.unlink()
        self.assertFalse(any("delete" in c.args for c in self.calls.call_args_list))
        self.vm.delete(None, before_handoff=True)
        self.assertEqual(self.vm.data["deleting"], "removed")

    def test_teardown_matches_network_handoff_and_numeric_ids(self):
        self.create()
        m = self.vm
        original = dict(stage="attached", generation=m.generation, network="b"*64, host=host.sha("10"))
        self.mac_owner(delegated=dict(zone=m.zone, proof=original))
        doc = dict(status="VERIFIED", phase="destroying", retained=["network"],
                   handoff=dict(original, stage="retained"))
        for change in (dict(status="UNKNOWN"), dict(handoff=dict(doc["handoff"], host=host.sha("11")))):
            with self.assertRaises(ValueError):
                m.delete(dict(doc, **change))
        self.responses["disks"]["id"] = "12"
        with self.assertRaises(ValueError):
            m.delete(doc)
        self.responses["disks"]["id"] = "11"
        self.nic["accessConfigs"] = [{}]
        with self.assertRaises(ValueError):
            m.delete(doc)
        self.nic.pop("accessConfigs")
        self.assertFalse(any("delete" in c.args for c in self.calls.call_args_list))
        m.delete(doc)
        m.remove_identity()
        self.assertEqual([c.args[1] for c in self.calls.call_args_list if "delete" in c.args],
                         ["instances", "disks", "disks", "firewall-rules", "service-accounts"])
        with self.assertRaises(ValueError):
            m.delete(doc)

    def test_installer_rejects_bad_pin_and_foreign_host(self):
        (self.temp / "management.json").write_bytes(b"{}")
        with self.assertRaises(ValueError):
            install.stage(self.temp / "release", self.temp, "a"*64, "b"*40)
        with patch.object(install, "metadata", side_effect=["example-ultra", "other"]):
            with self.assertRaises(ValueError):
                install.context()
        env = install.environment(self.temp, {}, {})
        self.assertNotIn("CP_PERSONAL_RUN", env)
        self.assertFalse(any(name.startswith("GOOGLE_") for name in env))
        self.assertNotIn("PATH", install.ALLOWED)
