#!/usr/bin/env bash
# Put the browser page where the Worker serves it from (public/files):
# the bundled page from ../web, and the reader built to WebAssembly from
# ../crates/omacloud-web; and the connector for agents (public/connector),
# which the Worker uploads for subscribers and serves to nobody. Needs Rust's
# wasm32-unknown-unknown target.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
# Vite ships public/ whole, so clear all of it: a page that moved away
# would otherwise go up with every deploy.
rm -rf public
../scripts/build-connector.sh "$PWD/public/connector"
node build-web.mjs "$PWD/public/connector/omacloud_web.wasm"
