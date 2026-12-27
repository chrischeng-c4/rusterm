#!/usr/bin/env bash
set -euo pipefail

source "$(cd "$(dirname "$0")" && pwd)/names.sh"

# One-time setup: create a self-signed code-signing identity in the login keychain, so that
# scripts/bundle-app.sh can sign Rusterm.app and rush with a stable identity. macOS then keeps the
# privacy grants (TCC) across rebuilds.
#
# Usage:
#   create-signing-identity.sh          Create the identity (run once, by hand)
#
# Environment:
#   RUSTERM_SIGN_IDENTITY  Identity name (default: "Rusterm Local Signing"); must match bundle-app.sh.
#   RUSTERM_OPENSSL        openssl to use (default: the first openssl on PATH).
#
# Safe to run again:
#   - A valid identity with the name: nothing is done.
#   - A certificate with the name that is not a valid identity (for example the trust step was
#     cancelled): nothing is imported again, only the trust step is repeated.
#   - Two or more certificates with the name: the script stops. It never deletes keys.
#
# The script does not run during a normal install. It writes the key and the certificate only to a
# temporary folder, which is removed at the end. The key stays in the login keychain. Nothing is
# written to the repo.
#
# Prompts you will see: the trust step may ask for your login password. The first codesign use of
# the key shows a keychain prompt; choose "Always Allow".

NAME="${RUSTERM_SIGN_IDENTITY:-$NAMES_SIGN_IDENTITY}"
OPENSSL="${RUSTERM_OPENSSL:-openssl}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

if [[ ! -f "$KEYCHAIN" ]]; then
    KEYCHAIN="$HOME/Library/Keychains/login.keychain"
fi

# True when security lists NAME as a valid code-signing identity. The listing is captured into a
# variable first: piping security into grep -q can make security fail with SIGPIPE under pipefail.
has_valid_identity() {
    local listing
    listing="$(security find-identity -v -p codesigning 2>/dev/null || true)"
    [[ "$listing" == *"\"$NAME\""* ]]
}

if has_valid_identity; then
    echo "==> The code-signing identity \"$NAME\" is already in the keychain. Nothing to do."
    exit 0
fi

WORK="$(mktemp -d "$NAMES_SIGNING_TMP")"
cleanup() {
    rm -rf "$WORK"
}
trap cleanup EXIT

# Certificates named NAME that are in the keychain but are not valid identities (PEM text).
EXISTING="$(security find-certificate -a -c "$NAME" -p 2>/dev/null || true)"
EXISTING_COUNT="$(grep -c 'BEGIN CERTIFICATE' <<< "$EXISTING" || true)"

if [[ "$EXISTING_COUNT" -gt 1 ]]; then
    echo "error: $EXISTING_COUNT certificates named \"$NAME\" are in the keychain, and none is a valid identity." >&2
    echo "Open Keychain Access, delete the extra certificates named \"$NAME\" (and their keys), then run this script again." >&2
    exit 1
fi

if [[ "$EXISTING_COUNT" -eq 1 ]]; then
    echo "==> A certificate named \"$NAME\" is already in the keychain, but it is not a valid identity."
    echo "==> Not importing it again. Repeating the trust step only."
    printf '%s\n' "$EXISTING" > "$WORK/cert.pem"
else
    PASS="$("$OPENSSL" rand -hex 16)"

    # The extensions make the certificate usable for code signing: codeSigning EKU and digitalSignature.
    cat > "$WORK/openssl.cnf" << CNF
[req]
distinguished_name = dn
x509_extensions = v3_codesign
prompt = no

[dn]
CN = $NAME

[v3_codesign]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CNF

    echo "==> Creating the self-signed certificate \"$NAME\" (valid for 10 years)..."
    "$OPENSSL" req -x509 -newkey rsa:2048 -nodes -days 3650 \
        -config "$WORK/openssl.cnf" \
        -keyout "$WORK/key.pem" -out "$WORK/cert.pem"

    # PKCS#12 with the legacy PBE and SHA-1 MAC. The OpenSSL 3 defaults (PBES2/AES, SHA-256 MAC)
    # are rejected by macOS security import ("MAC verification failed"), so the options are explicit.
    "$OPENSSL" pkcs12 -export -inkey "$WORK/key.pem" -in "$WORK/cert.pem" \
        -out "$WORK/identity.p12" -passout "pass:$PASS" -name "$NAME" \
        -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1

    echo "==> Importing into $KEYCHAIN ..."
    security import "$WORK/identity.p12" -k "$KEYCHAIN" -P "$PASS" -T /usr/bin/codesign
fi

echo "==> Trusting the certificate for code signing (macOS may ask for the login password)..."
if ! security add-trusted-cert -r trustRoot -p codeSign -k "$KEYCHAIN" "$WORK/cert.pem"; then
    echo "error: the trust step did not finish. Run this script again; it will not import a second copy." >&2
    exit 1
fi

if has_valid_identity; then
    echo "==> Done. The identity \"$NAME\" is ready. Run ./scripts/bundle-app.sh --print-sign-identity to check."
else
    echo "error: \"$NAME\" is still not listed by security find-identity -v -p codesigning." >&2
    echo "Open Keychain Access, find the certificate \"$NAME\", and set Code Signing to Always Trust." >&2
    exit 1
fi
