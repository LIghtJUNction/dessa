import tempfile
import unittest
from pathlib import Path

from bump_version import bump


class VersionBumpTest(unittest.TestCase):
    def test_bump_changes_only_root_package(self):
        for mode, expected in [("none", "1.2.3"), ("patch", "1.2.4"), ("minor", "1.3.0"), ("major", "2.0.0")]:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "Cargo.toml").write_text('[package]\nname = "dessa"\nversion = "1.2.3"\n\n[dependencies]\nother = "1.2.3"\n')
                (root / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "dessa"\nversion = "1.2.3"\n\n[[package]]\nname = "other"\nversion = "1.2.3"\n')
                self.assertEqual(bump(root, mode), expected)
                self.assertIn(f'version = "{expected}"', (root / "Cargo.toml").read_text())
                self.assertIn('name = "other"\nversion = "1.2.3"', (root / "Cargo.lock").read_text())

    def test_stale_lock_fails_before_writing_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = '[package]\nname = "dessa"\nversion = "1.2.3"\n'
            (root / "Cargo.toml").write_text(manifest)
            (root / "Cargo.lock").write_text('version = 4\n')
            with self.assertRaises(ValueError):
                bump(root, "patch")
            self.assertEqual((root / "Cargo.toml").read_text(), manifest)


if __name__ == "__main__":
    unittest.main()

