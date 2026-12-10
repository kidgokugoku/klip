#!/usr/bin/env bash
# Idempotent local codesigning setup for macOS builds.
#
# Creates (once) a self-signed code-signing identity "Klip Local Self-Signed"
# in a dedicated dev keychain under ~/.local/share/klip/signing and puts that
# keychain in the user search list (mirrors the alttab-local setup), so Tauri
# builds sign without prompts.
#
# Why: ad-hoc signed builds get a new designated requirement (binary hash) on
# every rebuild, so macOS TCC grants such as Accessibility must be re-granted
# after every local install. A stable signing identity keeps the requirement
# stable and the grants survive rebuilds.
#
# Machine-local only: the private key never lives in this repo. CI release
# builds do not use this identity (they sign with the updater key, and the
# macOS bundle signing identity is only injected by `just build-desktop`).
set -euo pipefail

IDENTITY="Klip Local Self-Signed"
SIGNING_DIR="${KLIP_SIGNING_DIR:-$HOME/.local/share/klip/signing}"
KC="$SIGNING_DIR/klip-dev.keychain"
KCP="klip-dev"
CRT="$SIGNING_DIR/klip-local.crt"
KEY="$SIGNING_DIR/klip-local.key"
P12="$SIGNING_DIR/klip-local.p12"
NOTES="$SIGNING_DIR/NOTES.txt"
DAYS=3650

mkdir -p "$SIGNING_DIR"
chmod 700 "$SIGNING_DIR"

identity_ready() {
  [[ -f "$KC" ]] || return 1
  security unlock-keychain -p "$KCP" "$KC" 2>/dev/null || return 1
  security find-identity -p codesigning "$KC" 2>/dev/null | grep -Fq "$IDENTITY"
}

if ! identity_ready; then
  # Missing or half-created (e.g. a failed first import): rebuild the keychain.
  # The cert/key pair is kept, so the identity fingerprint stays the same.
  if [[ -f "$KC" ]]; then
    security delete-keychain "$KC" 2>/dev/null || rm -rf "$KC"
  fi
  if [[ ! -f "$CRT" ]]; then
    openssl genrsa -out "$KEY" 2048
    chmod 600 "$KEY"
    openssl req -new -x509 -key "$KEY" -out "$CRT" -days "$DAYS" -sha256 \
      -subj "/CN=$IDENTITY" \
      -addext "basicConstraints=critical,CA:false" \
      -addext "keyUsage=critical,digitalSignature" \
      -addext "extendedKeyUsage=critical,codeSigning"
    chmod 644 "$CRT"
  fi

  P12PASS="$(openssl rand -hex 16)"
  # -legacy: macOS `security import` rejects OpenSSL 3's default PKCS#12
  # encryption ("MAC verification failed").
  openssl pkcs12 -export -legacy -inkey "$KEY" -in "$CRT" -out "$P12" \
    -passout "pass:$P12PASS" -name "$IDENTITY"
  chmod 600 "$P12"

  security create-keychain -p "$KCP" "$KC"
  security import "$P12" -k "$KC" -P "$P12PASS" -A -T /usr/bin/codesign
  security set-key-partition-list -S apple-tool:,apple: -s -k "$KCP" "$KC" >/dev/null
  printf 'p12 password: %s\nkeychain: %s (password %s)\nidentity CN: %s\n' \
    "$P12PASS" "$KC" "$KCP" "$IDENTITY" >"$NOTES"
  chmod 600 "$NOTES"
  echo "created local signing identity in $KC"
fi

security unlock-keychain -p "$KCP" "$KC"
security list-keychains -d user -s "$HOME/Library/Keychains/login.keychain-db" "$KC"
security find-identity -p codesigning "$KC" | grep -F "$IDENTITY" >/dev/null || {
  echo "identity '$IDENTITY' not usable for codesigning in $KC" >&2
  exit 1
}
echo "signing identity ready: $IDENTITY"
