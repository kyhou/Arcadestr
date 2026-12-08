#!/usr/bin/env bash
# Verifies that <dir> holds exactly the expected release assets for
# <version>, writes and checks <dir>/SHA256SUMS, and writes release notes for
# <tag> at <sha> to <notes-file>. Run from a full-history checkout.
#
# Usage: assemble.sh <version> <tag> <sha> <dir> <notes-file>
set -euo pipefail

version="$1"
tag="$2"
sha="$3"
dir="$4"
notes="$5"

# Built assets. latest.json (the in-app updater manifest) is generated below
# from the *.sig files and added afterwards.
expected=(
  "arcadestr-$version-1-x86_64.pkg.tar.zst"
  "Arcadestr-$version-linux-x86_64.deb"
  "Arcadestr-$version-linux-x86_64.rpm"
  "Arcadestr-$version-macos-arm64.dmg"
  "Arcadestr-$version-macos-arm64.app.tar.gz"
  "Arcadestr-$version-macos-arm64.app.tar.gz.sig"
  "Arcadestr-$version-macos-x86_64.dmg"
  "Arcadestr-$version-macos-x86_64.app.tar.gz"
  "Arcadestr-$version-macos-x86_64.app.tar.gz.sig"
  "Arcadestr-$version-windows-x86_64-setup.exe"
  "Arcadestr-$version-windows-x86_64-setup.exe.sig"
  "Arcadestr-$version-windows-x86_64.msi"
  "Arcadestr-$version-windows-x86_64.msi.sig"
)

actual="$(cd "$dir" && find . -mindepth 1 -maxdepth 1 -printf '%P\n' | LC_ALL=C sort)"
wanted="$(printf '%s\n' "${expected[@]}" | LC_ALL=C sort)"
if [[ "$actual" != "$wanted" ]]; then
  echo "::error::release assets differ from the expected set" >&2
  diff <(echo "$wanted") <(echo "$actual") >&2 || true
  exit 1
fi
for asset in "${expected[@]}"; do
  [[ -s "$dir/$asset" ]] || { echo "::error::$asset is empty" >&2; exit 1; }
done

previous="$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' "$sha^" 2>/dev/null || true)"
if [[ -n "$previous" ]]; then
  changes_heading="Changes since $previous"
  changes="$(git log --no-merges --format='- %s (%h)' "$previous..$sha")"
else
  changes_heading="Changes"
  changes="First release; earlier history is not itemized."
fi
{
  echo "Arcadestr $tag, built from \`$sha\`."
  echo
  echo "This is a pre-release. The installers are **not code-signed**; see"
  echo "[installing a release](https://github.com/kyhou/Arcadestr/blob/$sha/docs/releasing.md#installing-a-release)"
  echo "for the Windows and macOS warnings and how to verify \`SHA256SUMS\`."
  echo
  echo "## $changes_heading"
  echo
  echo "$changes"
} >"$notes"

# The update notice shows these notes inside the app, so they hold only the
# change list.
manifest_notes="$(mktemp)"
trap 'rm -f "$manifest_notes"' EXIT
printf '%s\n' "$changes" >"$manifest_notes"
python3 "$(dirname "$0")/updater-manifest.py" "$version" "$tag" "$dir" "$manifest_notes" \
  "${RELEASE_REPOSITORY:-kyhou/Arcadestr}" "$(git show -s --format=%cI "$sha")" >"$dir/latest.json"
expected+=("latest.json")

(cd "$dir" && LC_ALL=C sha256sum -- "${expected[@]}" >SHA256SUMS && sha256sum --check --strict SHA256SUMS)
echo "Assembled ${#expected[@]} assets for $tag; notes in $notes"
