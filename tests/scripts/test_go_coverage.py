"""Exercise the Go coverage recipe without building native SDK dependencies."""

import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class GoCoverageTest(unittest.TestCase):
    def test_secret_server_runs_with_race_and_propagates_failure(self):
        for status, defer_kvm in ((0, False), (17, False), (0, True)):
            with self.subTest(status=status, defer_kvm=defer_kvm), tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch).resolve()
                for module in (
                    "sdks/go", "src/deps/libgvproxy-sys/gvproxy-bridge",
                    "apps/runner", "apps/image-service", "apps/secret-server",
                ):
                    (root / module).mkdir(parents=True)
                # Exercise the coverage recipe without downloading the bridge dependency.
                bridge = root / "src/deps/libgvproxy-sys/gvproxy-bridge"
                (bridge / "go-with-gvproxy-patch.sh").write_text('exec go "$@"\n')
                tools = root / "bin"
                tools.mkdir()
                go = tools / "go"
                go.write_text(
                    "#!/usr/bin/env python3\n"
                    "import json, os, sys\n"
                    "from pathlib import Path\n"
                    "with open(os.environ['GO_COVERAGE_LOG'], 'a') as log:\n"
                    "    log.write(json.dumps([str(Path.cwd()), sys.argv[1:], os.getenv('GOWORK')]) + '\\n')\n"
                    "if Path.cwd().name == 'runner' and '-run' in sys.argv:\n"
                    "    tags = os.environ['GOFLAGS'].removeprefix('-tags=').split(',')\n"
                    "    if 'boxlite_integration' not in tags or 'boxlite_runner' not in tags:\n"
                    "        sys.exit('missing native Runner coverage tags')\n"
                    "profile = next(arg.split('=', 1)[1] for arg in sys.argv if arg.startswith('-coverprofile='))\n"
                    "block = 'hardware' if '-run' in sys.argv else 'ordinary'\n"
                    "Path(profile).write_text(f'mode: atomic\\n{block}.go:1.1,1.2 1 1\\n')\n"
                    "sys.exit(int(os.environ['SECRET_TEST_STATUS']) if Path.cwd().name == 'secret-server' else 0)\n"
                )
                go.chmod(0o755)
                (root / "Makefile").write_text(
                    f"PROJECT_ROOT := {root}\n"
                    f"include {ROOT / 'make/coverage.mk'}\n"
                    "dev\\:go:\n\t@:\n"
                    + ".DEFAULT:\n" + (ROOT / "Makefile").read_text().split(".DEFAULT:\n", 1)[1]
                )
                log = root / "calls.jsonl"
                result = subprocess.run(
                    ["make", "coverage:go", *(["_coverage-go-kvm"] if defer_kvm else [])], cwd=root, text=True,
                    capture_output=True, timeout=20,
                    env={**os.environ, "PATH": f"{tools}:{os.environ['PATH']}",
                         "GO_COVERAGE_LOG": str(log), "SECRET_TEST_STATUS": str(status),
                         "GO_COVERAGE_DEFER_KVM": "1" if defer_kvm else ""},
                )
                self.assertTrue(log.exists(), result.stderr)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                secret_calls = [call for call in calls if call[0] == str(root / "apps/secret-server")]
                self.assertEqual(len(secret_calls), 1, "coverage:go never executed Secret Server tests")
                _, args, gowork = secret_calls[0]
                self.assertEqual(gowork, "off")
                for arg in ("test", "-race", "-covermode=atomic", "-coverpkg=./...", "./..."):
                    self.assertIn(arg, args)
                self.assertIn(f"-coverprofile={root}/target/coverage/secret-server.out", args)
                self.assertEqual(result.returncode == 0, status == 0, result.stderr)

                ordinary = {Path(cwd).name: args for cwd, args, _ in calls if '-run' not in args}
                self.assertEqual(len(ordinary), 5)
                focused = {Path(cwd).name: args for cwd, args, _ in calls if '-run' in args}
                self.assertEqual(set(focused), {'go', 'runner'} if defer_kvm else set())
                if defer_kvm:
                    for module, tests in {
                        'go': ['TestSSHUsageConfiguredLocalBoxReturnsOwnedEmptyBatchWithoutBoot',
                               'TestNestedVirtualizationCreateAuthorization'],
                        'runner': ['TestRunnerDrainsPollOnSIGTERM', 'TestNestedVirtualizationRunnerCreateAndReplay',
                                   'TestIntegrationBoxLifecycleHTTP', 'TestIntegrationUploadOverwriteHTTP',
                                   'TestRunnerClientAdapterLifecycle', 'TestRunnerStartupWithEmptyRuntime',
                                   'TestCheckpointNativeCandidateOwnership', 'TestLegacyAgentNativeDiskTransfer',
                                   'TestMigrationNativeDiskAcrossIndependentRunners', 'TestMigrationAgentBinding',
                                   'TestMigrationNativeReclaimRequiresConfirmedAbsence', 'TestMigrationReplayWithoutAgents',
                                   'TestMigrationDirectAgentSource', 'TestMigrationDiscardWithKeylessRecovery',
                                   'TestEmptyInventoryClearsPreviousAllocation',
                                   'TestCollectorKeepsLastAllocationWhenRuntimeCloses',
                                   'TestInspectRunnerServicesTracksRuntimeHealth',
                                   'TestHeartbeatIncludesMetricsForHealthyRuntime',
                                   'TestHeartbeatReportsRuntimeFailureWithoutMetricsAndRetries',
                                   'TestGetBoxInfoDistinguishesMissingBoxFromUnavailableRuntime'],
                    }.items():
                        args = focused[module]
                        selector = args[args.index('-run') + 1]
                        self.assertEqual(ordinary[module][ordinary[module].index('-skip') + 1], selector)
                        for case in tests:
                            self.assertRegex(case, selector)
                        if module == 'runner':
                            self.assertNotRegex('TestRunnerStartupFailures', selector)
                            for package in ('./cmd/runner', './pkg/boxlite', './pkg/api/controllers', './pkg/backend',
                                            './internal/metrics', './pkg/runner', './pkg/runner/v2/healthcheck', './pkg/services'):
                                self.assertIn(package, args)
                        self.assertIsNone(re.search(selector, 'TestIntegrationExecutionInventoryRecoveryHTTP'))
                        self.assertNotIn('./...', args)
                        profile = root / 'target/coverage' / ('go-sdk.out' if module == 'go' else 'runner.out')
                        self.assertEqual(profile.read_text().splitlines(),
                                         ['mode: atomic', 'ordinary.go:1.1,1.2 1 1', 'hardware.go:1.1,1.2 1 1'])
                else:
                    self.assertTrue(all('-skip' not in args for args in ordinary.values()))
