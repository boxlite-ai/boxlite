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

    def test_allows_shared_library_composition(self):
        self.assertFalse(violations("cp-runner", {"cp-contracts", "cp-rpc", "rusqlite"}))
        self.assertFalse(violations("cp-api", {"cp-database", "sqlx-core"}))
        self.assertFalse(violations("cp-contracts", {"prost", "tarpc", "tokio"}))


if __name__ == "__main__":
    unittest.main()
