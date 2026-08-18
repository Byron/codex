"""Select sandboxed native V8 inputs for a Cargo build."""

import hashlib
import os
import shutil
import sys
import tempfile
from pathlib import Path

from .dotslash import default_cache_root, download_archive
from .targets import REPO_ROOT

sys.path.insert(0, str(REPO_ROOT / "codex-rs/scripts"))
sys.path.insert(0, str(REPO_ROOT / ".github/scripts"))

import build_cargo_v8
from rusty_v8_bazel import (
    SANDBOX_ARTIFACT_PROFILE,
    resolved_v8_crate_version,
    rusty_v8_checksum_manifest_path,
)
from rusty_v8_module_bazel import parse_checksum_manifest


def cargo_v8_env(target: str) -> dict[str, str]:
    if os.environ.get("V8_FROM_SOURCE") in {"true", "1", "yes"}:
        return {}

    archive = os.environ.get("RUSTY_V8_ARCHIVE")
    binding = os.environ.get("RUSTY_V8_SRC_BINDING_PATH")
    if bool(archive) != bool(binding):
        raise RuntimeError(
            "Set RUSTY_V8_ARCHIVE and RUSTY_V8_SRC_BINDING_PATH together."
        )
    if os.environ.get("RUSTY_V8_SKIP_DOWNLOAD") in {"true", "1", "yes"}:
        raise RuntimeError("Unset RUSTY_V8_SKIP_DOWNLOAD to link the selected archive.")
    if archive:
        return {}
    if (
        "CODEX_BAZEL_BIN" in os.environ
        or shutil.which("bazel")
        or (
            target in build_cargo_v8.WINDOWS_TARGETS
            and os.environ.get("CODEX_V8_GIT_BASH")
        )
    ):
        return build_cargo_v8.cargo_env(target)
    return release_v8_env(target)


def release_v8_env(target: str) -> dict[str, str]:
    version = resolved_v8_crate_version()
    checksums = parse_checksum_manifest(rusty_v8_checksum_manifest_path(version))
    profile = f"{SANDBOX_ARTIFACT_PROFILE}_{target}"
    archive = (
        f"rusty_v8_{profile}.lib.gz"
        if target in build_cargo_v8.WINDOWS_TARGETS
        else f"librusty_v8_{profile}.a.gz"
    )
    binding = f"src_binding_{profile}.rs"
    if not {archive, binding} <= checksums.keys():
        raise RuntimeError(
            f"No pinned sandboxed V8 release pair for {target} at {version}."
        )

    cache = default_cache_root() / f"rusty-v8-{version}-{target}"
    url = f"https://github.com/openai/codex/releases/download/rusty-v8-v{version}"
    for name in (archive, binding):
        artifact = cache / name
        if has_checksum(artifact, checksums[name]):
            continue
        cache.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=cache) as directory:
            download = Path(directory) / name
            download_archive(f"{url}/{name}", download)
            if not has_checksum(download, checksums[name]):
                raise RuntimeError(
                    f"Sandboxed V8 artifact {name} failed SHA-256 verification."
                )
            download.replace(artifact)

    return {
        "RUSTY_V8_ARCHIVE": str(cache / archive),
        "RUSTY_V8_SRC_BINDING_PATH": str(cache / binding),
        "RUSTY_V8_ARCHIVE_SHA256": checksums[archive],
    }


def has_checksum(path: Path, expected: str) -> bool:
    try:
        with path.open("rb") as artifact:
            return hashlib.file_digest(artifact, "sha256").hexdigest() == expected
    except FileNotFoundError:
        return False
