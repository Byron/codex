"""Exercise Cargo V8 selection in the package builder."""

import hashlib
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex_package import v8

GNU = "x86_64-unknown-linux-gnu"
PAIR = {
    "RUSTY_V8_ARCHIVE": "/path with spaces/v8.a",
    "RUSTY_V8_SRC_BINDING_PATH": "/path with spaces/binding.rs",
}
PAIR_WITH_DIGEST = {**PAIR, "RUSTY_V8_ARCHIVE_SHA256": "f" * 64}


class V8PackageTest(unittest.TestCase):
    def test_native_and_explicit_inputs_bypass_bazel(self):
        for override in ({"V8_FROM_SOURCE": "1"}, PAIR, PAIR_WITH_DIGEST):
            with (
                self.subTest(override=override),
                patch.dict(os.environ, override, clear=True),
            ):
                self.assertEqual(v8.cargo_v8_env(GNU), {})

    def test_partial_override_or_skipped_archive_fails_before_build(self):
        for key in (
            "RUSTY_V8_ARCHIVE",
            "RUSTY_V8_SRC_BINDING_PATH",
            "RUSTY_V8_SKIP_DOWNLOAD",
        ):
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, key):
                with patch.dict(os.environ, {key: "1"}, clear=True):
                    v8.cargo_v8_env(GNU)

    def test_without_bazel_downloads_and_reuses_only_verified_release_files(self):
        archive = f"librusty_v8_ptrcomp_sandbox_release_{GNU}.a.gz"
        binding = f"src_binding_ptrcomp_sandbox_release_{GNU}.rs"
        payloads = {archive: b"archive", binding: b"binding"}
        checksums = {
            name: hashlib.sha256(data).hexdigest() for name, data in payloads.items()
        }

        def download(_url: str, destination: Path) -> None:
            destination.write_bytes(payloads[destination.name])

        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory)
            manifest = cache / "checksums.sha256"
            manifest.write_text(
                "".join(f"{value}  {name}\n" for name, value in checksums.items()),
                encoding="utf-8",
            )
            with (
                patch.dict(os.environ, {}, clear=True),
                patch.object(v8.shutil, "which", return_value=None),
                patch.object(v8, "resolved_v8_crate_version", return_value="152.2.0"),
                patch.object(
                    v8, "rusty_v8_checksum_manifest_path", return_value=manifest
                ),
                patch.object(v8, "default_cache_root", return_value=cache),
                patch.object(v8, "download_archive", side_effect=download) as fetch,
            ):
                env = v8.cargo_v8_env(GNU)
                self.assertEqual(
                    Path(env["RUSTY_V8_ARCHIVE"]).read_bytes(), payloads[archive]
                )
                cached_binding = Path(env["RUSTY_V8_SRC_BINDING_PATH"])
                self.assertEqual(cached_binding.read_bytes(), payloads[binding])
                self.assertEqual(env["RUSTY_V8_ARCHIVE_SHA256"], checksums[archive])
                self.assertEqual(v8.cargo_v8_env(GNU), env)
                self.assertEqual(fetch.call_count, 2)

                cached_binding.write_bytes(b"corrupt cache")
                payloads[binding] = b"bad download"
                with self.assertRaisesRegex(
                    RuntimeError, "failed SHA-256 verification"
                ):
                    v8.cargo_v8_env(GNU)
                self.assertEqual(cached_binding.read_bytes(), b"corrupt cache")


if __name__ == "__main__":
    unittest.main()
