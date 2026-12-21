#!/usr/bin/env bash
# Build do instalador MSI do Agnes Token Proxy (WiX v3, Git Bash).
# Uso: bash packaging/build-msi.sh
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release

# WiX v3.14 portable (baixado de github.com/wixtoolset/wix3; sobrescreva com WIX_DIR=...)
WIX_DIR="${WIX_DIR:-/c/Users/Pichau/.tools/wix314}"
CANDLE="$WIX_DIR/candle.exe"
LIGHT="$WIX_DIR/light.exe"
[ -x "$CANDLE" ] || { echo "candle.exe nao encontrado em $WIX_DIR (defina WIX_DIR)"; exit 1; }

# Versao vem de Cargo.toml: uma fonte só, sem drift entre exe e MSI.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
OUT="dist/agnesproxy-${VERSION}-x64.msi"
mkdir -p dist _scratch/wixobj

"$CANDLE" -arch x64 -dExePath="$(cygpath -w target/release/agnesproxy.exe)" \
  -dLicensePath="$(cygpath -w LICENSE)" \
  -dVersion="$VERSION" \
  -out _scratch/wixobj/agnesproxy.wixobj packaging/product.wxs

"$LIGHT" -out "$OUT" _scratch/wixobj/agnesproxy.wixobj

rm -rf _scratch/wixobj
SIZE=$(wc -c < "$OUT")
echo "MSI: $(cygpath -w "$OUT") ($SIZE bytes)"
