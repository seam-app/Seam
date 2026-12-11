#!/usr/bin/env bash
# Generate a persistent self-signed macOS code-signing certificate (.p12) once.
#
# Run from Git Bash on Windows or Terminal on macOS:
#   bash scripts/generate-macos-codesign-cert.sh
#
# Writes output OUTSIDE the repository (default: $HOME/.seam-signing).
# Refuses to write inside any git working tree so secrets never enter git.
set -euo pipefail


CERT_CN="${SEAM_CODESIGN_CN:-Seam Code Signing}"
VALID_DAYS="${SEAM_CODESIGN_DAYS:-3650}"
OUT_DIR="${1:-$HOME/.seam-signing}"

if ! command -v openssl >/dev/null 2>&1; then
  echo "Error: openssl is required (available in Git Bash on Windows and on macOS)." >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
chmod 700 "$OUT_DIR" 2>/dev/null || true

# Resolve absolute paths to guarantee the output folder is NOT inside the Seam repository.
OUT_REAL="$(cd "$OUT_DIR" && pwd -P)"
if REPO_TOP="$(git rev-parse --show-toplevel 2>/dev/null)"; then
  REPO_REAL="$(cd "$REPO_TOP" && pwd -P)"
  case "$OUT_REAL" in
    "$REPO_REAL"|"$REPO_REAL"/*)
      echo "Error: refusing to write signing keys inside the git repository ($REPO_REAL)." >&2
      echo "Pass an output directory outside the repository, e.g.: bash scripts/generate-macos-codesign-cert.sh \"\$HOME/.seam-signing\"" >&2
      exit 1
      ;;
  esac
fi

P12_PATH="$OUT_REAL/seam-codesign.p12"
CRT_PATH="$OUT_REAL/seam-codesign.crt"
if [ -e "$P12_PATH" ]; then
  echo "Error: $P12_PATH already exists." >&2
  echo "Keep using the existing certificate so macOS privacy grants survive updates." >&2
  echo "Remove it manually only if you intentionally want to rotate the signing identity." >&2
  exit 1
fi

P12_PASS="${SEAM_CODESIGN_P12_PASSWORD:-}"
if [ -z "$P12_PASS" ]; then
  read -r -s -p "Enter password to protect seam-codesign.p12: " P12_PASS
  echo
  read -r -s -p "Confirm password: " P12_PASS_CONFIRM
  echo
  if [ -z "$P12_PASS" ]; then
    echo "Error: password cannot be empty." >&2
    exit 1
  fi
  if [ "$P12_PASS" != "$P12_PASS_CONFIRM" ]; then
    echo "Error: passwords did not match." >&2
    exit 1
  fi
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

cat > "$TMP_DIR/codesign.cnf" <<EOF
[ req ]
distinguished_name = dn
x509_extensions    = codesign_ext
prompt             = no

[ dn ]
CN = $CERT_CN

[ codesign_ext ]
basicConstraints       = critical, CA:false
keyUsage               = critical, digitalSignature
extendedKeyUsage       = critical, codeSigning
subjectKeyIdentifier   = hash
authorityKeyIdentifier = keyid, issuer
EOF

# Generate RSA 4096 key + long-lived self-signed code-signing certificate.
openssl req -x509 -newkey rsa:4096 -sha256 -days "$VALID_DAYS" -nodes \
  -keyout "$TMP_DIR/key.pem" \
  -out "$CRT_PATH" \
  -config "$TMP_DIR/codesign.cnf"

# OpenSSL 3.x defaults to PBES2/AES256 PKCS#12, which macOS `security import` rejects
# with a misleading "MAC verification failed" error unless `-legacy` is passed.
PKCS12_FLAGS=()
if openssl pkcs12 -help 2>&1 | grep -q -- '-legacy'; then
  PKCS12_FLAGS+=(-legacy)
fi

export SEAM_TMP_P12_PASS="$P12_PASS"
openssl pkcs12 -export \
  "${PKCS12_FLAGS[@]}" \
  -inkey "$TMP_DIR/key.pem" \
  -in "$CRT_PATH" \
  -name "$CERT_CN" \
  -passout env:SEAM_TMP_P12_PASS \
  -out "$P12_PATH"
unset SEAM_TMP_P12_PASS

chmod 600 "$P12_PATH" 2>/dev/null || true
chmod 644 "$CRT_PATH" 2>/dev/null || true

FINGERPRINT="$(openssl x509 -in "$CRT_PATH" -noout -fingerprint -sha256)"

echo
echo "Created macOS code-signing certificate (outside the repository):"
echo "  PKCS#12 bundle: $P12_PATH"
echo "  Public cert:    $CRT_PATH"
echo "  Identity CN:    $CERT_CN"
echo "  Validity:       $VALID_DAYS days"
echo "  $FINGERPRINT"
echo
echo "Next steps:"
echo "  1. Back up $P12_PATH and its password in a password manager."
echo "  2. Base64-encode for GitHub Actions secret MACOS_CODESIGN_P12:"
echo "       base64 -w 0 \"$P12_PATH\"   # Git Bash / Linux"
echo "       base64 -i \"$P12_PATH\" | tr -d '\\n'   # macOS"
echo "  3. Set repository secrets in the GitHub repository:"
echo "       MACOS_CODESIGN_P12          = <base64 output>"
echo "       MACOS_CODESIGN_P12_PASSWORD = <password you entered>"
echo "       MACOS_CODESIGN_IDENTITY     = $CERT_CN"
