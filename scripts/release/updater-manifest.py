#!/usr/bin/env python3
"""Writes the in-app updater manifest (latest.json) for a release.

The desktop app reads it twice: the update notice uses `version` and
`notes`; the Tauri updater on Windows and macOS downloads the platform's
`url` and rejects it unless it matches `signature` (the bundle's .sig file,
made with the key whose public half is in desktop/tauri.conf.json).

Usage: updater-manifest.py <version> <tag> <assets-dir> <notes-file> <owner/repo> <pub-date>
"""

import base64
import binascii
import json
import sys
from pathlib import Path


def platforms(version: str) -> dict[str, str]:
    """Updater target -> release asset. The Windows keys follow the updater's
    lookup order: `{os}-{arch}-{installer}`, then `{os}-{arch}`."""
    prefix = f"Arcadestr-{version}"
    nsis = f"{prefix}-windows-x86_64-setup.exe"
    return {
        "windows-x86_64-nsis": nsis,
        "windows-x86_64-msi": f"{prefix}-windows-x86_64.msi",
        "windows-x86_64": nsis,
        "darwin-x86_64": f"{prefix}-macos-x86_64.app.tar.gz",
        "darwin-aarch64": f"{prefix}-macos-arm64.app.tar.gz",
    }


def signature(path: Path) -> str:
    text = path.read_text(encoding="utf-8").strip()
    try:
        decoded = base64.b64decode(text, validate=True)
    except binascii.Error as error:
        raise SystemExit(f"{path.name} is not a base64 updater signature: {error}")
    if not decoded.startswith(b"untrusted comment:") or b"\ntrusted comment:" not in decoded:
        raise SystemExit(f"{path.name} is not a minisign updater signature")
    return text


def main() -> None:
    version, tag, assets, notes, repo, pub_date = sys.argv[1:]
    assets_dir = Path(assets)
    base = f"https://github.com/{repo}/releases/download/{tag}"
    manifest = {
        "version": version,
        "notes": Path(notes).read_text(encoding="utf-8"),
        "pub_date": pub_date,
        "platforms": {
            target: {
                "signature": signature(assets_dir / f"{asset}.sig"),
                "url": f"{base}/{asset}",
            }
            for target, asset in platforms(version).items()
        },
    }
    json.dump(manifest, sys.stdout, indent=2)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
