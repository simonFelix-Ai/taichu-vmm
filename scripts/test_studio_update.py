# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Exercise signed upgrades with a throwaway key and no network access."""
import base64
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import studio_update as u


class Updates(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.key = self.root / "key"
        subprocess.run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt",
                        "ec_paramgen_curve:P-256", "-out", self.key], check=True)
        subprocess.run(["openssl", "pkey", "-in", self.key, "-pubout",
                        "-out", self.root / "studio-public.pem"], check=True)
        self.files = {}
        self.releases = []
        self.requests = []
        self.clock = 1700000000
        self.cache = self.root / "cache"
        self.cache.mkdir()
        self.release(u.BASE)
        bootstrap = self.root / "bootstrap"
        bootstrap.write_bytes(self.files[f"{u.DOWNLOAD}/{u.BASE}/studio-update.json"])
        for mock in (patch.dict(u.os.environ, {"TAICHU_OFFLINE": "0"}),
                     patch.multiple(u, CACHE=self.cache, HERE=self.root, BOOTSTRAP=bootstrap,
                                    fetch=self.fetch), patch.object(u.time, "time", lambda: self.clock)):
            mock.start()
            self.addCleanup(mock.stop)

    def release(self, tag):
        self.releases.append(dict(tag_name=tag, draft=False, prerelease=False))
        data = tag.encode()
        payload = json.dumps(dict(tag=tag, sha256={u.ARCH: hashlib.sha256(data).hexdigest()}))
        signature = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", self.key],
                                            input=payload.encode())
        self.files[f"{u.DOWNLOAD}/{tag}/studio-update.json"] = json.dumps(
            dict(payload=payload, signature=base64.b64encode(signature).decode())).encode()
        self.files[f"{u.DOWNLOAD}/{tag}/{u.NAME}"] = data

    def fetch(self, url, target, timeout):
        self.requests.append(url)
        if url.startswith(u.API):
            if self.releases is None:
                raise OSError("offline")
            target.write_text(json.dumps(self.releases))
        else:
            target.write_bytes(self.files[url])

    def run_update(self, rollback=False):
        with tempfile.TemporaryDirectory(dir=self.cache) as work:
            return u.resolve(Path(work), rollback).read_text()

    def test_first_install_filters_and_orders(self):
        self.release("studio-v0.10.0")
        self.release("studio-v0.9.0")
        self.releases.extend([dict(tag_name=tag, draft=draft, prerelease=pre) for tag, draft, pre in [
            ("v9.0.0", False, False), ("studio-v1.0.0-beta", False, False),
            ("studio-v2.0.0", True, False), ("studio-v3.0.0", False, True)]])
        self.assertEqual(self.run_update(), "studio-v0.10.0")
        self.requests.clear()
        self.clock += 86399
        self.assertEqual(self.run_update(), "studio-v0.10.0")
        self.assertFalse(self.requests)

    def test_upgrade_rollback_and_skip(self):
        self.assertEqual(self.run_update(), u.BASE)
        self.release("studio-v0.2.0")
        self.clock += 86400
        self.assertEqual(self.run_update(), "studio-v0.2.0")
        self.assertEqual(self.run_update(rollback=True), u.BASE)
        self.clock += 86400
        self.assertEqual(self.run_update(), u.BASE)
        self.release("studio-v0.3.0")
        self.clock += 86400
        self.assertEqual(self.run_update(), "studio-v0.3.0")
        (self.cache / "studio-v0.3.0" / u.NAME).write_bytes(b"corrupt")
        self.assertEqual(self.run_update(), u.BASE)

    def test_bad_signature_checksum_and_outage(self):
        self.assertEqual(self.run_update(), u.BASE)
        tag = "studio-v0.2.0"
        self.release(tag)
        key = f"{u.DOWNLOAD}/{tag}/studio-update.json"
        self.files[key] = self.files[key].replace(b"0.2.0", b"0.3.0")
        self.clock += 86400
        self.assertEqual(self.run_update(), u.BASE)
        self.release(tag)
        self.files[f"{u.DOWNLOAD}/{tag}/{u.NAME}"] = b"invalid"
        self.clock += 86400
        self.assertEqual(self.run_update(), u.BASE)
        self.assertFalse((self.cache / tag / u.NAME).exists())
        self.releases = None
        self.clock += 86400
        self.assertEqual(self.run_update(), u.BASE)
        self.requests.clear()
        self.assertEqual(self.run_update(), u.BASE)
        self.assertFalse(self.requests)

    def test_download_interruption_and_no_downgrade(self):
        self.release("studio-v0.2.0")
        self.assertEqual(self.run_update(), "studio-v0.2.0")
        self.release("studio-v0.3.0")
        del self.files[f"{u.DOWNLOAD}/studio-v0.3.0/{u.NAME}"]
        self.clock += 86400
        self.assertEqual(self.run_update(), "studio-v0.2.0")
        self.releases = self.releases[:1]
        self.clock += 86400
        self.assertEqual(self.run_update(), "studio-v0.2.0")

    def test_signed_manifest_cannot_be_replayed_for_another_tag(self):
        self.assertEqual(self.run_update(), u.BASE)
        self.release("studio-v0.2.0")
        self.files[f"{u.DOWNLOAD}/studio-v0.2.0/studio-update.json"] = u.BOOTSTRAP.read_bytes()
        self.clock += 86400
        self.assertEqual(self.run_update(), u.BASE)
        self.assertNotIn(f"{u.DOWNLOAD}/studio-v0.2.0/{u.NAME}", self.requests)

    def test_legacy_cache_offline(self):
        folder = self.cache / u.BASE
        folder.mkdir()
        path = folder / u.NAME
        path.write_text(u.BASE)
        path.chmod(0o755)
        self.releases = None
        self.assertEqual(self.run_update(), u.BASE)
        with self.assertRaises(ValueError):
            self.run_update(rollback=True)

    def test_explicit_offline_never_bootstraps_or_polls(self):
        with patch.dict(u.os.environ, {"TAICHU_OFFLINE": "1"}):
            with self.assertRaisesRegex(ValueError, "TAICHU_STUDIO_BIN"):
                self.run_update()
            self.assertFalse(self.requests)
        self.assertEqual(self.run_update(), u.BASE)
        self.release("studio-v0.2.0")
        self.clock += 86400
        self.requests.clear()
        with patch.dict(u.os.environ, {"TAICHU_OFFLINE": "1"}):
            self.assertEqual(self.run_update(), u.BASE)
            self.assertFalse(self.requests)
        # An offline launch must leave the next online update due.
        self.assertEqual(self.run_update(), "studio-v0.2.0")

    def test_explicit_offline_uses_verified_fallback(self):
        self.assertEqual(self.run_update(), u.BASE)
        tag = "studio-v0.2.0"
        self.release(tag)
        self.clock += 86400
        self.assertEqual(self.run_update(), tag)
        (self.cache / tag / u.NAME).write_bytes(b"corrupt")
        self.clock += 86400
        self.requests.clear()
        with patch.dict(u.os.environ, {"TAICHU_OFFLINE": "1"}):
            self.assertEqual(self.run_update(), u.BASE)
            self.assertFalse(self.requests)


if __name__ == "__main__":
    unittest.main()
