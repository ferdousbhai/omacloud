#!/usr/bin/env bash
# The web page (web/) on throwaway accounts: builds the WebAssembly reader,
# starts scripts/fake-s3.py with a CORS rule for the page, syncs a few files
# into it, runs the daemon so what the page uploads is taken in, and serves the
# page. Prints a web code (it carries the repository's key), what export prints
# (it opens with the password) and a live web link; and a web code for the
# same files in Google Drive, on scripts/fake-gdrive.py, which opens to read.
# Ctrl-C ends it. It serves, and checks nothing.
#
#   scripts/web-files.sh [path/to/omacloud]
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
OMACLOUD=$(realpath "${1:-target/debug/omacloud}")
port=${WEB_PORT:-8097}
work=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  rm -rf "${work:?}"
}
trap cleanup EXIT

cargo build --locked --release -q -p omacloud-web --target wasm32-unknown-unknown \
  --config 'profile.release.opt-level="z"' \
  --config 'profile.release.package.scrypt.opt-level=3' \
  --config 'profile.release.lto=true' \
  --config 'profile.release.codegen-units=1' \
  --config 'profile.release.panic="abort"' \
  --config 'profile.release.strip=true'
mkdir -p "$work/site" "$work/A/Notes" "$work/A/Photos"
cp web/*.html web/*.css web/*.js web/manifest.json docs/overview.png "$work/site/"
cp "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/omacloud_web.wasm" "$work/site/"

echo key-one >"$work/keys"
FAKE_S3_CORS=http://127.0.0.1:$port python3 scripts/fake-s3.py "$work/port" "$work/keys" files &
pids+=($!)
for _ in $(seq 50); do
  [ -s "$work/port" ] && break
  sleep 0.1
done
endpoint=http://127.0.0.1:$(cat "$work/port")

mkdir -p "$work/A/Work/Reports"
echo "hello from the browser" >"$work/A/Notes/hello.txt"
printf '# Plan\n\n- one\n- two\n' >"$work/A/Work/plan.md"
printf 'quarter,sales\nQ1,10\nQ2,14\n' >"$work/A/Work/Reports/sales.csv"
head -c 3000000 /dev/urandom >"$work/A/Work/archive.bin"
# a few pictures, drawn here: plain colour gradients
python3 - "$work/A/Photos" <<'PY'
import struct, sys, zlib
def png(path, w, h, colour):
    rows = b"".join(b"\0" + b"".join(bytes(colour(x / w, y / h)) for x in range(w)) for y in range(h))
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    head = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    open(path, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
png(f"{sys.argv[1]}/sunrise.png", 320, 200, lambda x, y: (255, int(120 + 100 * y), int(60 + 120 * x)))
png(f"{sys.argv[1]}/sea.png", 320, 200, lambda x, y: (int(20 + 40 * x), int(110 + 90 * y), int(170 + 70 * (1 - y))))
png(f"{sys.argv[1]}/forest.png", 200, 320, lambda x, y: (int(30 + 60 * x), int(90 + 120 * (1 - y)), int(50 + 40 * y)))
PY
on_tty() { SHELL=/bin/bash script -qefc "$(printf '%q ' "$@")" /dev/null </dev/null | tr -d '\r'; }
# the computer's home is $work/A, and its Notes, Photos and Work sync
at_home() { HOME=$work/A XDG_CONFIG_HOME=$work/A/.config XDG_DATA_HOME=$work/A/.local/share "$@"; }
export OMACLOUD_SECRET_ACCESS_KEY=secret-one
at_home on_tty "$OMACLOUD" --config "$work/a.toml" init --no-settings --folders Notes,Photos,Work --provider s3 \
  --endpoint "$endpoint" --region us-east-1 --bucket files --access-key-id key-one --device a >/dev/null
at_home "$OMACLOUD" --config "$work/a.toml" --styled sync >/dev/null 2>&1
printed=$(at_home on_tty "$OMACLOUD" --config "$work/a.toml" web-code | grep '^omacloud-web-')
exported=$(at_home on_tty "$OMACLOUD" --config "$work/a.toml" export | grep -v '^#')

# the same files in Google Drive, set up with a token allowed already
export OMACLOUD_GDRIVE_CLIENT_ID=web-client OMACLOUD_GDRIVE_CLIENT_SECRET=web-secret OMACLOUD_GDRIVE_REFRESH_TOKEN=web-allowed
: >"$work/gflags"
FAKE_GDRIVE_CORS=http://127.0.0.1:$port python3 scripts/fake-gdrive.py "$work/gport" "$work/gflags" \
  "$OMACLOUD_GDRIVE_CLIENT_ID" "$OMACLOUD_GDRIVE_CLIENT_SECRET" "$OMACLOUD_GDRIVE_REFRESH_TOKEN" &
pids+=($!)
for _ in $(seq 50); do
  [ -s "$work/gport" ] && break
  sleep 0.1
done
drive=http://127.0.0.1:$(cat "$work/gport")
export OMACLOUD_GDRIVE_API=$drive OMACLOUD_GDRIVE_OAUTH=$drive/oauth2
mkdir -p "$work/D"
cp -r "$work/A/Notes" "$work/A/Photos" "$work/A/Work" "$work/D/"
in_drive() { HOME=$work/D XDG_CONFIG_HOME=$work/D/.config XDG_DATA_HOME=$work/D/.local/share "$@"; }
in_drive on_tty "$OMACLOUD" --config "$work/d.toml" init --no-settings --folders Notes,Photos,Work --provider gdrive \
  --device d >/dev/null
in_drive "$OMACLOUD" --config "$work/d.toml" --styled sync >/dev/null 2>&1
drive_code=$(in_drive on_tty "$OMACLOUD" --config "$work/d.toml" web-code | grep '^omacloud-web-')

# a computer of the account, running: what the page uploads, it takes in
# A daemon pauses on a low, discharging battery; the test must not depend on the laptop's.
for config in "$work/a.toml"; do
  sed -i 's/^pause_on_battery_below = .*/pause_on_battery_below = 0/' "$config"
  grep -qx 'pause_on_battery_below = 0' "$config" || { echo "no battery threshold in $config" >&2; exit 1; }
done
at_home "$OMACLOUD" --config "$work/a.toml" watch --poll 2 >"$work/watch.log" 2>&1 &
pids+=($!)
(cd "$work/site" && python3 -m http.server "$port" --bind 127.0.0.1 >/dev/null 2>&1) &
pids+=($!)
cat <<END
Open http://127.0.0.1:$port and paste this, what \`omacloud web-code\` prints:

$printed

Or this, what \`omacloud export\` prints, which opens with the password:

$exported

The same files in Google Drive open, to read, with what \`omacloud web-code\` prints there:

$drive_code

Or follow a web link, what \`omacloud web-link\` shows (good for five minutes):

END
# the link's command waits for Enter, so it keeps a terminal of its own going
OMACLOUD_WEB_URL=http://127.0.0.1:$port/ at_home env SHELL=/bin/bash script -qefc \
  "$(printf '%q ' "$OMACLOUD" --config "$work/a.toml" web-link)" /dev/null < <(sleep 290) | stdbuf -oL tr -d '\r' | grep --line-buffered '#link=' &
pids+=($!)
echo
echo "(a throwaway account; Ctrl-C ends it)"
wait
