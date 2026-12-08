#!/usr/bin/env bash
# Generates the minisign key pair that signs in-app updates, writes the public
# key into desktop/tauri.conf.json, and prints how to store the private key as
# GitHub secrets. Run once, from the repository root; keep the private key and
# its password backed up: losing them means installed apps can no longer
# update themselves (users would have to reinstall manually).
#
# Usage: generate-updater-key.sh [private-key-path]
#   default path: ~/.tauri/arcadestr-updater.key
set -euo pipefail

key="${1:-$HOME/.tauri/arcadestr-updater.key}"
config="desktop/tauri.conf.json"
placeholder="REPLACE_WITH_UPDATER_PUBLIC_KEY"

[[ -f "$config" ]] || { echo "Run this from the repository root." >&2; exit 1; }
if [[ -e "$key" || -e "$key.pub" ]]; then
  echo "$key already exists; refusing to overwrite an existing signing key." >&2
  exit 1
fi
grep -q "\"pubkey\": \"$placeholder\"" "$config" || {
  echo "$config already has an updater public key. Replacing it would stop" >&2
  echo "installed apps from accepting updates; edit it by hand if you mean to." >&2
  exit 1
}

mkdir -p "$(dirname "$key")"
chmod 700 "$(dirname "$key")"
echo "Choose a password for the updater signing key (it is required in CI)."
cargo tauri signer generate --write-keys "$key"
chmod 600 "$key"

pubkey="$(tr -d '\n' <"$key.pub")"
[[ "$pubkey" =~ ^[A-Za-z0-9+/=]+$ ]] || { echo "Unexpected public key format in $key.pub" >&2; exit 1; }
python3 - "$config" "$placeholder" "$pubkey" <<'EOF'
import sys
path, placeholder, pubkey = sys.argv[1:]
text = open(path, encoding="utf-8").read()
updated = text.replace(f'"pubkey": "{placeholder}"', f'"pubkey": "{pubkey}"', 1)
assert updated != text
open(path, "w", encoding="utf-8").write(updated)
EOF

cat <<EOF

Public key written to $config. Commit that change.

Store the private key and its password as repository secrets, for example:

  gh secret set TAURI_SIGNING_PRIVATE_KEY < "$key"
  gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD

Back up $key and its password somewhere safe (a password manager).
EOF
