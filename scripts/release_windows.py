#!/usr/bin/env python3
"""Validate a Windows release ZIP and emit its Ed25519-signed windows-appcast.json."""
import argparse
import base64
from datetime import datetime, timezone
import json
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import zipfile

from macos_signing import ROOT, TEMP_ROOT, gopass, run
from release import SIGN_UPDATE_SHA256, sha256, sign_update
from sparkle_key import ENTRY, public_key

MINIMUM_WINDOWS_BUILD = 19041
PUBKEY_DER_PREFIX = bytes.fromhex("302a300506032b6570032100")


def validate_windows_archive(archive: Path) -> None:
    if not archive.is_file():
        raise ValueError(f"Windows archive does not exist: {archive}")
    with zipfile.ZipFile(archive, "r") as zf:
        names = zf.namelist()
        if names != ["CatGuard.exe"]:
            raise ValueError(f"Windows archive must contain only CatGuard.exe, found {names!r}")
        info = zf.getinfo("CatGuard.exe")
        if info.is_dir():
            raise ValueError("CatGuard.exe entry cannot be a directory")
        header = zf.read("CatGuard.exe")[:2]
        if header != b"MZ":
            raise ValueError("CatGuard.exe inside archive is not a valid Windows PE executable")


def verify_pure_ed25519(archive: Path, signature_b64: str, public_key_b64: str) -> None:
    """Independently cross-check the signature using OpenSSL raw Ed25519 (matching ed25519-dalek)."""
    pub_raw = base64.b64decode(public_key_b64, validate=True)
    sig_raw = base64.b64decode(signature_b64, validate=True)
    if len(pub_raw) != 32 or len(sig_raw) != 64:
        raise ValueError("Unexpected Ed25519 public key or signature length")
    with tempfile.TemporaryDirectory(prefix="catguard-win-verify-", dir=TEMP_ROOT) as tmp:
        tmp_dir = Path(tmp)
        pub_der = tmp_dir / "pub.der"
        sig_file = tmp_dir / "archive.sig"
        pub_der.write_bytes(PUBKEY_DER_PREFIX + pub_raw)
        sig_file.write_bytes(sig_raw)
        run(
            "openssl", "pkeyutl", "-verify",
            "-pubin", "-inkey", pub_der, "-keyform", "DER",
            "-rawin", "-in", archive, "-sigfile", sig_file,
        )


def write_windows_appcast(
    path: Path,
    archive: Path,
    signature_b64: str,
    version: str,
    build: int,
    minimum_windows_build: int = MINIMUM_WINDOWS_BUILD,
) -> dict:
    payload = {
        "version": version,
        "build": int(build),
        "pubDate": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "minimumWindowsBuild": int(minimum_windows_build),
        "url": f"https://github.com/oana-ffg/catguard/releases/download/v{version}/{archive.name}",
        "length": archive.stat().st_size,
        "sha256": sha256(archive),
        "edSignature": signature_b64,
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return payload


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True, help="Path to CatGuard-<version>-windows-x86_64.zip")
    parser.add_argument("--sparkle-tools", type=Path, required=True, help="Extracted official Sparkle 2.8.1 distribution")
    parser.add_argument("--output", type=Path, required=True, help="Output directory outside the repository")
    args = parser.parse_args()

    output = args.output.resolve()
    if output == ROOT or ROOT in output.parents:
        raise ValueError("Output must be outside the repository")
    tool = args.sparkle_tools.resolve() / "bin/sign_update"
    if sha256(tool) != SIGN_UPDATE_SHA256:
        raise ValueError("Unexpected sign_update binary; use the official Sparkle 2.8.1 distribution")

    info = plistlib.loads((ROOT / "Config/CatGuard-Info.plist").read_bytes())
    version = info["CFBundleShortVersionString"]
    build_str = info["CFBundleVersion"]
    if not build_str.isdecimal() or int(build_str) < 2:
        raise ValueError("CFBundleVersion must be monotonic")
    build = int(build_str)

    expected_name = f"CatGuard-{version}-windows-x86_64.zip"
    source_archive = args.archive.resolve()
    validate_windows_archive(source_archive)

    output.mkdir(parents=True, exist_ok=True)
    target_archive = output / expected_name
    if source_archive != target_archive:
        shutil.copy2(source_archive, target_archive)
    validate_windows_archive(target_archive)

    key = gopass(ENTRY)
    if public_key(key) != info["SUPublicEDKey"]:
        raise ValueError("gopass updater key differs from the compiled trust root")

    signature = sign_update(tool, target_archive, key)
    verify_pure_ed25519(target_archive, signature, info["SUPublicEDKey"])

    appcast = output / "windows-appcast.json"
    write_windows_appcast(appcast, target_archive, signature, version, build)
    feed_sig = sign_update(tool, appcast, key)
    verify_pure_ed25519(appcast, feed_sig, info["SUPublicEDKey"])
    (output / "windows-appcast.json.ed25519").write_text(feed_sig + "\n", encoding="utf-8")

    print(f"Signed Windows release assets in {output}: {expected_name}, windows-appcast.json", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError, zipfile.BadZipFile) as error:
        raise SystemExit(str(error)) from None
