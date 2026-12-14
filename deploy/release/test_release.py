import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import sys
import unittest
from unittest.mock import patch

import release


class SignTests(unittest.TestCase):
    def test_linux_packages_get_their_own_keys_next_to_the_appimage(self):
        with tempfile.TemporaryDirectory() as directory:
            dist = Path(directory) / "dist"
            dist.mkdir()
            for name in ("linux-x86_64.AppImage", "linux-x86_64.deb", "linux-x86_64.rpm",
                         "linux-aarch64.pkg.tar.zst", "windows-x86_64.exe", "macos-universal.dmg"):
                (dist / f"rusttalk-1.2.3-{name}").write_bytes(name.encode())
            key = Path(directory) / "key.pem"
            subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key],
                           check=True)
            with patch.dict(os.environ, {"RUSTTALK_RELEASE_PUBLIC_KEY": ""}), \
                    patch("builtins.print"):
                release.sign(key, dist, "1.2.3")
            platforms = json.loads((dist / "latest.json").read_text())["platforms"]
            self.assertEqual(sorted(platforms), [
                "linux-aarch64-arch", "linux-x86_64", "linux-x86_64-deb", "linux-x86_64-rpm",
                "macos-aarch64", "macos-x86_64", "windows-x86_64",
            ])
            # Older apps look up "linux-<arch>" and must still get the AppImage.
            self.assertEqual(platforms["linux-x86_64"]["file"],
                             "rusttalk-1.2.3-linux-x86_64.AppImage")
            self.assertEqual(platforms["linux-x86_64-deb"]["file"],
                             "rusttalk-1.2.3-linux-x86_64.deb")
            self.assertEqual(platforms["linux-aarch64-arch"]["file"],
                             "rusttalk-1.2.3-linux-aarch64.pkg.tar.zst")
            self.assertTrue((dist / "latest.json.sig").is_file())

    def test_a_package_for_another_system_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            dist = Path(directory)
            (dist / "rusttalk-1.2.3-windows-x86_64.deb").write_bytes(b"x")
            with patch.dict(os.environ, {"RUSTTALK_RELEASE_PUBLIC_KEY": ""}), \
                    self.assertRaises(SystemExit):
                release.sign(Path("unused"), dist, "1.2.3")


# The helper only ships in Linux packages and uses GNU dd.
@unittest.skipUnless(sys.platform.startswith("linux"), "Linux-only helper")
class InstallUpdateTests(unittest.TestCase):
    """The root helper's refusals; installing needs root, see the Docker test in the PR."""

    HELPER = Path(__file__).with_name("install-update")

    def run_helper(self, *args):
        return subprocess.run(["sh", self.HELPER, *map(str, args)], capture_output=True)

    def test_refuses_anything_but_the_checked_package(self):
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory) / "rusttalk.deb"
            package.write_bytes(b"package")
            good = hashlib.sha256(b"package").hexdigest()
            link = Path(directory) / "link.deb"
            link.symlink_to(package)
            for args in (
                ("deb", package),                       # missing hash
                ("snap", package, good),                # unknown format
                ("rpm", package, good),                 # extension does not match
                ("deb", "rusttalk.deb", good),          # relative path
                ("deb", "-rf.deb", good),               # looks like an option
                ("deb", package, good.upper()),         # not lowercase hex
                ("deb", package, good[:-1]),            # too short
                ("deb", link, good),                    # symlink
                ("deb", Path(directory) / "x.deb", good),  # missing
                ("deb", package, "0" * 64),             # swapped file
            ):
                with self.subTest(args=args):
                    result = self.run_helper(*args)
                    self.assertEqual(result.returncode, 2, result.stderr)
            # The swapped file is refused after the private copy, which is removed.
            self.assertIn(b"changed after it was checked",
                          self.run_helper("deb", package, "0" * 64).stderr)


if __name__ == "__main__":
    unittest.main()
