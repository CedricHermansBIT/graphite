#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

WEB_TOOLCHAIN="${GRAPHITE_WEB_TOOLCHAIN:-nightly-2026-09-20}"
WASM_BINDGEN_VERSION="0.2.128"

if ! command -v wasm-bindgen >/dev/null; then
  echo "Install wasm-bindgen-cli ${WASM_BINDGEN_VERSION} first." >&2
  exit 1
fi
installed_version="$(wasm-bindgen --version | awk '{print $2}')"
if [[ "$installed_version" != "$WASM_BINDGEN_VERSION" ]]; then
  echo "wasm-bindgen-cli ${WASM_BINDGEN_VERSION} is required; found ${installed_version}." >&2
  exit 1
fi

cargo +"$WEB_TOOLCHAIN" -Z build-std=std,panic_abort build --release --locked --lib --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir web/pkg target/wasm32-unknown-unknown/release/graphite.wasm
WASM_OUT=web/pkg/graphite_bg.wasm
if command -v wasm-opt >/dev/null; then
  before="$(wc -c < "$WASM_OUT")"
  # Match the features enabled by .cargo/config.toml (atomics, bulk memory)
  # and the defaults of current Rust wasm32 targets.
  wasm-opt -O3 \
    --enable-threads --enable-bulk-memory --enable-mutable-globals \
    --enable-sign-ext --enable-nontrapping-float-to-int \
    --enable-reference-types --enable-multivalue \
    -o "${WASM_OUT}.opt" "$WASM_OUT"
  mv "${WASM_OUT}.opt" "$WASM_OUT"
  printf 'wasm-opt -O3: %s -> %s bytes\n' "$before" "$(wc -c < "$WASM_OUT")"
else
  printf 'Notice: wasm-opt (binaryen) not found; skipping size optimization.\n' >&2
fi
python3 scripts/check-web-memory.py web/pkg/graphite.js
printf 'Built web/pkg. Serve web/ with COOP and COEP headers, e.g. python3 scripts/serve-web.py\n'
