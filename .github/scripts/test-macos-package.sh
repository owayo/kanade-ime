#!/bin/bash
# Build with a temporary identity on a disposable Mac.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
case "${1:-}" in
  ""|--pkg-only) ;;
  *) echo "Usage: $0 [--pkg-only]" >&2; exit 2 ;;
esac
folder=$(mktemp -d "${RUNNER_TEMP:?}/kanade-signing.XXXXXX")
keychain="$folder/ci.keychain-db"
trusted=false
# Installation runs in the next step. Fail the build if the signer is still trusted.
remove_ci_signer() {
  local status=$?
  if [ "$trusted" = true ]; then
    sudo security remove-trusted-cert -d "$folder/cert.pem" || status=1
  fi
  if [ -f "$keychain" ]; then
    security delete-keychain "$keychain" || status=1
  fi
  if [ "$trusted" = true ] && security verify-cert -q -L -p codeSign -c "$folder/cert.pem"; then
    echo "::error::The temporary code signing certificate is still trusted"
    status=1
  fi
  rm -rf "$folder"
  exit "$status"
}
trap remove_ci_signer EXIT

password=$(openssl rand -hex 24)
identity='Kanade installer CI'
# Downloads can outlive the runner and its signing key.
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=$identity" \
  -addext 'keyUsage=critical,digitalSignature' -addext 'extendedKeyUsage=critical,codeSigning' \
  -keyout "$folder/key.pem" -out "$folder/cert.pem"
openssl pkcs12 -export -inkey "$folder/key.pem" -in "$folder/cert.pem" \
  -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 \
  -out "$folder/ci.p12" -passout "pass:$password"
security create-keychain -p "$password" "$keychain"
security set-keychain-settings -lut 7200 "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$folder/ci.p12" -k "$keychain" -P "$password" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
security list-keychains -d user -s "$keychain" login.keychain-db
# Register trust without copying the certificate into the system keychain.
sudo security add-trusted-cert -d -r trustRoot -p codeSign "$folder/cert.pem"
trusted=true
if [ "${1:-}" = --pkg-only ]; then
  CODESIGN_IDENTITY="$identity" KANADE_NOTARIZE=0 bash .github/scripts/package-macos.sh --preview-pkg
else
  CODESIGN_IDENTITY="$identity" KANADE_NOTARIZE=0 bash .github/scripts/package-macos.sh
  bash .github/scripts/package-macos-preview.sh artifacts/macos.noindex/Kanade.app
fi
