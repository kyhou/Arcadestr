#!/usr/bin/env bash
# Copies the Tauri bundles for one platform out of target/release/bundle into
# <out-dir> under stable, versioned release names, and fails unless exactly
# one bundle of each expected kind exists.
#
# Usage: collect-bundles.sh <platform> <version> <out-dir>
#   platform: linux-x86_64 | windows-x86_64 | macos-x86_64 | macos-arm64
set -euo pipefail

platform="$1"
version="$2"
out="$3"
bundle_dir="target/release/bundle"
prefix="Arcadestr-$version-$platform"


# kind:extension:release-name:version-check. The version check is `name` (the
# bundle file name contains the version) or `plist` (the macOS updater archive
# is unversioned, so the version comes from the .app it was made from).
# Windows and macOS also ship the signed updater artifacts (*.sig and the
# macOS .app.tar.gz) produced by tauri.updater.conf.json.
case "$platform" in
  linux-x86_64)
    expected=("deb:deb:$prefix.deb:name" "rpm:rpm:$prefix.rpm:name")
    ;;
  windows-x86_64)
    expected=(
      "msi:msi:$prefix.msi:name" "msi:msi.sig:$prefix.msi.sig:name"
      "nsis:exe:$prefix-setup.exe:name" "nsis:exe.sig:$prefix-setup.exe.sig:name"
    )
    ;;
  macos-x86_64 | macos-arm64)
    expected=(
      "dmg:dmg:$prefix.dmg:name"
      "macos:app.tar.gz:$prefix.app.tar.gz:plist"
      "macos:app.tar.gz.sig:$prefix.app.tar.gz.sig:plist"
    )
    ;;
  *)
    echo "::error::unknown platform $platform" >&2
    exit 1
    ;;
esac

plist_version() {
  python3 -c 'import plistlib,sys; print(plistlib.load(open(sys.argv[1],"rb"))["CFBundleShortVersionString"])' "$1"
}

mkdir -p "$out"
for entry in "${expected[@]}"; do
  IFS=: read -r kind extension name check <<<"$entry"
  shopt -s nullglob
  matches=("$bundle_dir/$kind"/*."$extension")
  shopt -u nullglob
  if ((${#matches[@]} != 1)); then
    echo "::error::expected exactly one $kind bundle (*.$extension), found ${#matches[@]}: ${matches[*]:-none}" >&2
    exit 1
  fi
  case "$check" in
    name) found="$(basename "${matches[0]}")" ;;
    plist) found="$(plist_version "${matches[0]%%.app.tar.gz*}.app/Contents/Info.plist")" ;;
  esac
  [[ "$found" == *"$version"* ]] || {
    echo "::error::${matches[0]} is not for version $version" >&2
    exit 1
  }
  cp "${matches[0]}" "$out/$name"
  echo "$kind: ${matches[0]} -> $out/$name"
done
