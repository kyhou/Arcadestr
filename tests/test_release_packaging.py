"""Release asset contracts; no builds, downloads, or publication."""

import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class ReleaseAssets(unittest.TestCase):
    def test_wayland_dev_icon_installs_matching_launcher_and_png(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            data = work / "xdg data"
            checkout = work / "test checkout"
            script = checkout / "scripts/install-linux-dev-icon.sh"
            icon = checkout / "desktop/icons/icon.png"
            for path in (script, icon):
                path.parent.mkdir(parents=True)
                shutil.copyfile(ROOT / path.relative_to(checkout), path)
            subprocess.run(
                ["bash", str(script)], check=True, capture_output=True,
                env={**os.environ, "XDG_DATA_HOME": str(data)},
            )
            launcher = (data / "applications/arcadestr-desktop.desktop").read_text()
            self.assertIn(f'Exec="{checkout}/target/debug/arcadestr-desktop"\n', launcher)
            self.assertIn("Icon=arcadestr-desktop\n", launcher)
            installed_icon = data / "icons/hicolor/256x256/apps/arcadestr-desktop.png"
            self.assertEqual(installed_icon.read_bytes(), icon.read_bytes())

    def test_license_declarations_and_tauri_resources_agree(self):
        import tomllib

        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
        self.assertEqual(manifest["workspace"]["package"]["license"], "MIT OR Apache-2.0")
        config = json.loads((ROOT / "desktop/tauri.conf.json").read_text())
        resources = config["bundle"]["resources"]
        for name in ["LICENSE-MIT", "LICENSE-APACHE"]:
            self.assertEqual(resources[f"../{name}"], f"licenses/{name}")
            self.assertTrue((ROOT / name).is_file())

    def test_arch_recipe_builds_desktop_with_embedded_frontend(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            (work / "arcadestr-1.2.3").mkdir()
            recipe = (ROOT / "packaging/arch/PKGBUILD.in").read_text()
            (work / "PKGBUILD").write_text(recipe.replace("@VERSION@", "1.2.3"))
            result = subprocess.run(
                ["bash", "-ec", """
                    cargo() { printf '%s\\n' "$*"; }
                    source ./PKGBUILD
                    srcdir="$PWD"
                    build
                """],
                cwd=work, check=True, capture_output=True, text=True,
            )
            self.assertIn(
                "build --frozen --release -p arcadestr-desktop --features custom-protocol",
                result.stdout.splitlines(),
            )

    def test_arch_package_installs_licenses_and_wayland_launcher(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            source = work / "arcadestr-1.2.3"
            source.mkdir()
            for name in [
                "LICENSE-MIT", "LICENSE-APACHE",
                "desktop/icons/icon.png", "packaging/arch/arcadestr.desktop",
            ]:
                destination = source / name
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / name, destination)
            binary = source / "target/release/arcadestr-desktop"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"binary fixture")
            recipe = (ROOT / "packaging/arch/PKGBUILD.in").read_text()
            (work / "PKGBUILD").write_text(
                recipe.replace("@VERSION@", "1.2.3").replace("@SHA256@", "0" * 64)
            )
            package = work / "pkg"
            subprocess.run(
                ["bash", "-ec", 'source ./PKGBUILD; pkgdir="$1"; package',
                 "package-test", str(package)],
                cwd=work, check=True, capture_output=True,
            )
            for name in ["LICENSE-MIT", "LICENSE-APACHE"]:
                installed = package / "usr/share/licenses/arcadestr" / name
                self.assertEqual(installed.read_bytes(), (ROOT / name).read_bytes())
            product = json.loads((ROOT / "desktop/tauri.conf.json").read_text())["productName"]
            launcher = package / "usr/share/applications" / f"{product}.desktop"
            self.assertIn("Exec=arcadestr\n", launcher.read_text())
            self.assertIn("Icon=arcadestr\n", launcher.read_text())
            self.assertTrue((package / "usr/share/icons/hicolor/256x256/apps/arcadestr.png").is_file())

    def test_linux_collection_requires_deb_and_rpm_not_appimage(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            for kind, name in [
                ("deb", "Arcadestr_1.2.3_amd64.deb"),
                ("rpm", "Arcadestr-1.2.3-1.x86_64.rpm"),
            ]:
                bundle = work / "target/release/bundle" / kind
                bundle.mkdir(parents=True)
                (bundle / name).write_bytes(b"fixture")
            subprocess.run(
                ["bash", str(ROOT / "scripts/release/collect-bundles.sh"),
                 "linux-x86_64", "1.2.3", "dist"],
                cwd=work, check=True, capture_output=True,
            )
            self.assertEqual(
                sorted(path.suffix for path in (work / "dist").iterdir()),
                [".deb", ".rpm"],
            )

    def test_windows_collection_includes_updater_signatures(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            for kind, name in [
                ("msi", "Arcadestr_1.2.3_x64_en-US.msi"),
                ("msi", "Arcadestr_1.2.3_x64_en-US.msi.sig"),
                ("nsis", "Arcadestr_1.2.3_x64-setup.exe"),
                ("nsis", "Arcadestr_1.2.3_x64-setup.exe.sig"),
            ]:
                bundle = work / "target/release/bundle" / kind
                bundle.mkdir(parents=True, exist_ok=True)
                (bundle / name).write_bytes(name.encode())
            subprocess.run(
                ["bash", str(ROOT / "scripts/release/collect-bundles.sh"),
                 "windows-x86_64", "1.2.3", "dist"],
                cwd=work, check=True, capture_output=True,
            )
            collected = {path.name: path.read_bytes() for path in (work / "dist").iterdir()}
            self.assertEqual(collected, {
                "Arcadestr-1.2.3-windows-x86_64.msi": b"Arcadestr_1.2.3_x64_en-US.msi",
                "Arcadestr-1.2.3-windows-x86_64.msi.sig": b"Arcadestr_1.2.3_x64_en-US.msi.sig",
                "Arcadestr-1.2.3-windows-x86_64-setup.exe": b"Arcadestr_1.2.3_x64-setup.exe",
                "Arcadestr-1.2.3-windows-x86_64-setup.exe.sig": b"Arcadestr_1.2.3_x64-setup.exe.sig",
            })

    def test_macos_collection_versions_the_updater_archive_from_the_app(self):
        import plistlib

        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            bundle = work / "target/release/bundle"
            (bundle / "dmg").mkdir(parents=True)
            (bundle / "dmg/Arcadestr_1.2.3_aarch64.dmg").write_bytes(b"dmg")
            contents = bundle / "macos/Arcadestr.app/Contents"
            contents.mkdir(parents=True)
            (bundle / "macos/Arcadestr.app.tar.gz").write_bytes(b"archive")
            (bundle / "macos/Arcadestr.app.tar.gz.sig").write_bytes(b"sig")
            command = [
                "bash", str(ROOT / "scripts/release/collect-bundles.sh"),
                "macos-arm64", "1.2.3", "dist",
            ]
            with open(contents / "Info.plist", "wb") as plist:
                plistlib.dump({"CFBundleShortVersionString": "1.2.2"}, plist)
            stale = subprocess.run(command, cwd=work, capture_output=True)
            self.assertNotEqual(stale.returncode, 0)
            with open(contents / "Info.plist", "wb") as plist:
                plistlib.dump({"CFBundleShortVersionString": "1.2.3"}, plist)
            subprocess.run(command, cwd=work, check=True, capture_output=True)
            self.assertEqual(
                sorted(path.name for path in (work / "dist").iterdir()),
                [
                    "Arcadestr-1.2.3-macos-arm64.app.tar.gz",
                    "Arcadestr-1.2.3-macos-arm64.app.tar.gz.sig",
                    "Arcadestr-1.2.3-macos-arm64.dmg",
                ],
            )

    def _write_release_assets(self, assets: Path) -> list[str]:
        import base64

        names = [
            "arcadestr-1.2.3-1-x86_64.pkg.tar.zst",
            "Arcadestr-1.2.3-linux-x86_64.deb",
            "Arcadestr-1.2.3-linux-x86_64.rpm",
            "Arcadestr-1.2.3-macos-arm64.dmg",
            "Arcadestr-1.2.3-macos-arm64.app.tar.gz",
            "Arcadestr-1.2.3-macos-x86_64.dmg",
            "Arcadestr-1.2.3-macos-x86_64.app.tar.gz",
            "Arcadestr-1.2.3-windows-x86_64-setup.exe",
            "Arcadestr-1.2.3-windows-x86_64.msi",
        ]
        for name in list(names):
            (assets / name).write_bytes(name.encode())
            if name.endswith((".app.tar.gz", ".exe", ".msi")):
                signature = base64.b64encode(
                    f"untrusted comment: signature from tauri secret key\nRW{name}\n"
                    f"trusted comment: file:{name}\nsig\n".encode()
                ).decode()
                (assets / f"{name}.sig").write_text(signature + "\n")
                names.append(f"{name}.sig")
        return names

    def test_assembly_includes_arch_package_and_rejects_old_appimage(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            assets = work / "assets"
            assets.mkdir()
            names = self._write_release_assets(assets)
            command = [
                "bash", str(ROOT / "scripts/release/assemble.sh"),
                "1.2.3", "v1.2.3", "HEAD", str(assets), str(work / "notes.md"),
            ]
            subprocess.run(command, cwd=ROOT, check=True, capture_output=True)
            checksums = (assets / "SHA256SUMS").read_text().splitlines()
            self.assertEqual(len(checksums), len(names) + 1)
            for line in checksums:
                digest, name = line.split()
                self.assertEqual(digest, hashlib.sha256((assets / name).read_bytes()).hexdigest())
            for name in ["SHA256SUMS", "latest.json", names[0]]:
                (assets / name).unlink()
            (assets / "Arcadestr-1.2.3-linux-x86_64.AppImage").write_bytes(b"old")
            result = subprocess.run(command, cwd=ROOT, capture_output=True)
            self.assertNotEqual(result.returncode, 0)

    def test_assembly_writes_updater_manifest_from_signatures(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            assets = work / "assets"
            assets.mkdir()
            self._write_release_assets(assets)
            subprocess.run(
                ["bash", str(ROOT / "scripts/release/assemble.sh"),
                 "1.2.3", "v1.2.3", "HEAD", str(assets), str(work / "notes.md")],
                cwd=ROOT, check=True, capture_output=True,
                env={**os.environ, "RELEASE_REPOSITORY": "owner/repo"},
            )
            manifest = json.loads((assets / "latest.json").read_text())
            self.assertEqual(manifest["version"], "1.2.3")
            self.assertNotIn("code-signed", manifest["notes"])
            self.assertRegex(manifest["pub_date"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d[+-]\d\d:\d\d$")
            base = "https://github.com/owner/repo/releases/download/v1.2.3/"
            expected = {
                "windows-x86_64-nsis": "Arcadestr-1.2.3-windows-x86_64-setup.exe",
                "windows-x86_64-msi": "Arcadestr-1.2.3-windows-x86_64.msi",
                "windows-x86_64": "Arcadestr-1.2.3-windows-x86_64-setup.exe",
                "darwin-x86_64": "Arcadestr-1.2.3-macos-x86_64.app.tar.gz",
                "darwin-aarch64": "Arcadestr-1.2.3-macos-arm64.app.tar.gz",
            }
            self.assertEqual(set(manifest["platforms"]), set(expected))
            for target, asset in expected.items():
                entry = manifest["platforms"][target]
                self.assertEqual(entry["url"], base + asset)
                self.assertEqual(entry["signature"], (assets / f"{asset}.sig").read_text().strip())

    def test_assembly_rejects_a_signature_that_is_not_minisign(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            assets = work / "assets"
            assets.mkdir()
            self._write_release_assets(assets)
            (assets / "Arcadestr-1.2.3-windows-x86_64.msi.sig").write_text("bm90IGEgc2lnbmF0dXJl\n")
            result = subprocess.run(
                ["bash", str(ROOT / "scripts/release/assemble.sh"),
                 "1.2.3", "v1.2.3", "HEAD", str(assets), str(work / "notes.md")],
                cwd=ROOT, capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse((assets / "SHA256SUMS").exists())

    def test_updater_artifacts_are_enabled_only_by_the_release_override(self):
        config = json.loads((ROOT / "desktop/tauri.conf.json").read_text())
        self.assertNotIn("createUpdaterArtifacts", config["bundle"])
        self.assertEqual(
            config["plugins"]["updater"]["endpoints"],
            ["https://github.com/kyhou/Arcadestr/releases/latest/download/latest.json"],
        )
        override = json.loads((ROOT / "desktop/tauri.updater.conf.json").read_text())
        self.assertEqual(override, {"bundle": {"createUpdaterArtifacts": True}})


if __name__ == "__main__":
    unittest.main()
