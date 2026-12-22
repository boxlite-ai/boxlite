import unittest
from dependencies import violations


class Boundaries(unittest.TestCase):
    def test_detects_indirect_database_and_reverse_edges(self):
        self.assertEqual(violations("boxlite", {"reqwest", "cp-contracts"}), {"cp-contracts"})
        self.assertEqual(violations("cp-runner", {"helper", "sqlx-core"}), {"sqlx-core"})
        self.assertEqual(violations("cp-contracts", {"cp-rpc", "redis", "tarpc"}),
                         {"cp-rpc", "redis"})
        self.assertEqual(violations("cp-common", {"cp-api", "cp-runner"}),
                         {"cp-api", "cp-runner"})
        self.assertEqual(violations("cp-autoscaler", {"cp-storage", "cp-pubsub"}),
                         {"cp-storage", "cp-pubsub"})

    def test_only_runner_can_link_runtime_in_production(self):
        self.assertEqual(violations("cp-api", {"cp-http", "boxlite"}), {"boxlite"})
        self.assertEqual(violations("cp-http", {"boxlite"}), {"boxlite"})
        self.assertFalse(violations("cp-runner", {"boxlite"}))

    def test_common_stays_independent_of_rpc_protocol(self):
        self.assertEqual(violations("cp-common", {"cp-contracts", "tarpc", "reqwest"}),
                         {"cp-contracts", "tarpc"})

    def test_extracted_clients_do_not_depend_on_services(self):
        for client in ("cp-commerce", "cp-storage"):
            with self.subTest(client=client):
                self.assertEqual(violations(client, {"cp-api", "cp-http", "cp-common"}), {"cp-api"})

    def test_clickhouse_is_only_for_test_and_benchmark_queries(self):
        for package in ("cp-api", "cp-runner", "cp-audit", "cp-common", "cp-http"):
            self.assertEqual(violations(package, {"clickhouse"}), {"clickhouse"})

    def test_allows_shared_library_composition(self):
        self.assertFalse(violations("cp-runner", {"cp-contracts", "cp-rpc", "rusqlite"}))
        self.assertFalse(violations("cp-api", {"cp-database", "sqlx-core"}))
        self.assertFalse(violations("cp-contracts", {"prost", "tarpc", "tokio"}))


if __name__ == "__main__":
    unittest.main()
