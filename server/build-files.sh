#!/usr/bin/env bash
# Put the browser page where the Worker serves it from (public/files):
# the bundled page from ../web, and the reader built to WebAssembly from
# ../crates/omacloud-web. Needs Rust's wasm32-unknown-unknown target.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
# Vite ships public/ whole, so clear all of it: a page that moved away
# would otherwise go up with every deploy.
rm -rf server/public
# Optimize the wasm binary for size while keeping scrypt fast at opt-level=3.
cargo build --locked --release -q -p omacloud-web --target wasm32-unknown-unknown \
  --config 'profile.release.opt-level="z"' \
  --config 'profile.release.package.scrypt.opt-level=3' \
  --config 'profile.release.lto=true' \
  --config 'profile.release.codegen-units=1' \
  --config 'profile.release.panic="abort"' \
  --config 'profile.release.strip=true'
node server/build-web.mjs "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/omacloud_web.wasm"
