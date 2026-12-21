"""Fault injection exercises the checker without changing the working tree."""

import copy
import unittest

from wire import check, manifests, source


class Wire(unittest.TestCase):
    def test_rejects_changed_source(self):
        clean = source()
        versions = manifests()
        check(clean, versions)
        for old, new in [
            ('tag = "4")]\n    pub host_epoch', 'tag = "3")]\n    pub host_epoch'),
            ('uint64, tag = "1"', 'uint32, tag = "1"'),
            ('string, optional', 'string'),
            ('Submit = 1', 'Submit = 99'),
            ('enumeration = "Method"', 'enumeration = "CapacityKind"'),
        ]:
            with self.subTest(change=new):
                changed = clean.replace(old, new, 1)
                self.assertNotEqual(changed, clean)
                with self.assertRaises(ValueError):
                    check(changed, versions)

    def test_rejects_reuse_even_if_new_manifest_matches(self):
        versions = manifests()
        forged = copy.deepcopy(versions[-1])
        forged["messages"]["RegisterReply"]["3"] = "recycled:string"
        changed = source().replace("pub struct RegisterReply {", """
            pub struct RegisterReply {
                #[prost(string, tag = "3")]
                pub recycled: String,
        """)
        check(changed, [forged])
        with self.assertRaisesRegex(ValueError, "reassigned RegisterReply.3"):
            check(changed, [*versions, forged])


if __name__ == "__main__":
    unittest.main()
