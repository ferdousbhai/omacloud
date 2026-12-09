#!/usr/bin/env bash
# Put the browser page where the Worker serves it from (public/files):
# the page's files from ../web, and the reader built to WebAssembly from
# ../crates/omacloud-web; and the connector for agents (public/connector),
# which the Worker uploads for subscribers and serves to nobody. Needs Rust's
# wasm32-unknown-unknown target.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
(cd .. && cargo build --locked --release -q -p omacloud-web --target wasm32-unknown-unknown)
out=public/files
# Vite ships public/ whole, so clear all of it: a page that moved away
# would otherwise go up with every deploy.
rm -rf public
mkdir -p "$out"
cp ../web/index.html ../web/style.css ../web/*.js "$out/"
cp "../${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/omacloud_web.wasm" "$out/"
../scripts/build-connector.sh "$PWD/public/connector"
