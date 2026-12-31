#!/usr/bin/env bash
# Everything an account does in Google Drive: loopback OAuth sign-in, create-only
# appends via pre-generated IDs, two computers converging (including a >5 MiB file
# over resumable upload), concurrent push races, retries across Drive's 403 rate
# limit and 503, rotation, plain restic export, and a lost computer cut off
# immediately by revoking the Google OAuth grant.
#
#   scripts/gdrive-sync.sh [path/to/omacloud]
#
# Runs on scripts/fake-gdrive.py, needing nothing installed.
set -euo pipefail
trap 'echo "failed at line $LINENO: $BASH_COMMAND"' ERR

OMACLOUD=${1:-target/debug/omacloud}
OMACLOUD=$(realpath "$OMACLOUD")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT

flags=$work/flags
: >"$flags"
export OMACLOUD_GDRIVE_CLIENT_ID=gdrive-client-one
export OMACLOUD_GDRIVE_CLIENT_SECRET=gdrive-secret-one
python3 "$here/fake-gdrive.py" "$work/port" "$flags" "$OMACLOUD_GDRIVE_CLIENT_ID" "$OMACLOUD_GDRIVE_CLIENT_SECRET" &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/port" ] && break; sleep 0.1; done
endpoint=http://127.0.0.1:$(cat "$work/port")
export OMACLOUD_GDRIVE_API=$endpoint
export OMACLOUD_GDRIVE_OAUTH=$endpoint/oauth2

# each computer's home is a directory of the test's, its Documents the folder that syncs
at_home() {
  local home=$work/${1^^}; shift
  mkdir -p "$home/Documents"
  HOME=$home XDG_CONFIG_HOME=$home/.config XDG_DATA_HOME=$home/.local/share "$@"
}
oc() { local dev=$1; shift; at_home "$dev" "$OMACLOUD" --config "$work/$dev.toml" --styled "$@"; }
on_tty() { SHELL=/bin/bash script -qefc "$(printf '%q ' "$@")" /dev/null </dev/null | tr -d '\r'; }
oc_tty() { local dev=$1; shift; at_home "$dev" on_tty "$OMACLOUD" --config "$work/$dev.toml" "$@"; }
# computer $2 asks to join with code $3, and $1 approves it by fingerprint
join() {
  local fp
  fp=$(OMACLOUD_JOIN_CODE=$3 oc "$2" init --no-settings --device "$2" 2>&1 | sed -n "s/^this device's fingerprint: //p")
  oc "$1" devices 2>/dev/null | grep -q "$fp" || { echo "request not visible on $1"; exit 1; }
  oc "$1" devices approve "$fp" >/dev/null
}
# a computer's fingerprint, as its status says
fingerprint() { at_home "$1" "$OMACLOUD" --config "$work/$1.toml" --quiet status | python3 -c 'import json, sys; print(json.load(sys.stdin)["this_device"]["fingerprint"])'; }

# Run a command that opens Google Drive OAuth on a loopback port and drive the
# stand-in redirect automatically.
with_oauth() {
  local log=$1
  shift
  SHELL=/bin/bash script -qefc "$(printf '%q ' "$@")" "$log" </dev/null >/dev/null 2>&1 &
  local cmd=$!
  pids+=("$cmd")
  local url=
  for _ in $(seq 600); do
    [ -f "$log" ] && url=$(tr -d '\r' <"$log" | grep -o "http://127.0.0.1:[0-9]*/oauth2/auth?[^ ]*" | head -n 1 || true)
    [ -n "$url" ] && break
    sleep 0.1
  done
  [ -n "$url" ] || { cat "$log"; echo "no Google OAuth URL printed"; exit 1; }
  grep -q "scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive.file" <<<"$url" || { echo "wrong scope: $url"; exit 1; }
  grep -q "prompt=consent" <<<"$url" || { echo "missing prompt=consent: $url"; exit 1; }
  curl -fsSL "$url" | grep -q "Google Drive is connected" || { echo "loopback sign-in failed"; exit 1; }
  wait "$cmd" || { cat "$log"; exit 1; }
}

# 1. Create an account via loopback OAuth sign-in
at_home a with_oauth "$work/init.log" "$OMACLOUD" --config "$work/a.toml" init --no-settings --provider gdrive --device a
[ "$(stat -c %a "$work/a.toml")" = 600 ] || { echo "config with Google Drive token is readable by others"; exit 1; }
grep -q "in your Google Drive" "$work/init.log" || { cat "$work/init.log"; exit 1; }
oc a status | grep -q "your Google Drive, its Omacloud folder" || { oc a status; exit 1; }
if at_home a "$OMACLOUD" --config "$work/a.toml" status --json | grep -q "gdrive-secret-one"; then
  echo "Google Drive client secret leaked in status"; exit 1
fi
echo "init over loopback OAuth: ok"

# 2. Second computer joins with a join code and syncs, including a >5 MiB file (resumable upload)
join a b "$(oc_tty a devices join-code | grep '^omacloud-join-')"
A=$work/A/Documents B=$work/B/Documents C=$work/C/Documents
mkdir -p "$A/docs"
echo "over google drive" >"$A/docs/a.txt"
head -c 6000000 /dev/urandom >"$A/big.bin"
oc a sync >/dev/null
oc b sync >/dev/null
echo "back from b" >"$B/docs/b.txt"
rm "$B/big.bin"
oc b sync >/dev/null
oc a sync >/dev/null
diff -r --no-dereference "$A" "$B"
[ ! -e "$A/big.bin" ]
echo "two computers + resumable upload: ok"

# 3. Concurrent push races: pre-generated Drive file IDs serialize appends with 409
for round in 1 2 3; do
  echo "a $round" >"$A/docs/race-a-$round"
  echo "b $round" >"$B/docs/race-b-$round"
  oc a sync >/dev/null &
  racer=$!
  pids+=("$racer")
  oc b sync >/dev/null
  wait "$racer"
done
oc a sync >/dev/null
oc b sync >/dev/null
oc a sync >/dev/null
diff -r --no-dereference "$A" "$B"
[ "$(find "$A/docs" -name 'race-*' | wc -l)" = 6 ]
echo "racing for a position, three rounds: ok"

# 4. Flaky Drive (403 userRateLimitExceeded + 503): retries without falsely failing key_refused
echo flaky >"$flags"
echo "through a rate limit" >"$A/docs/flaky.txt"
oc a sync >/dev/null
oc b sync >/dev/null
diff -r --no-dereference "$A" "$B"
: >"$flags"
echo "retries across 403 rate limit and 503: ok"

# 5. A web code opens Google Drive in a browser, to read: it names the
# client, its token and where both are, and carries the repository's key.
# A web link, which needs an address read without the key, refuses it cleanly
code=$(oc_tty a web code | grep '^omacloud-web-')
python3 - "${code#omacloud-web-}" "$OMACLOUD_GDRIVE_CLIENT_ID" "$endpoint" <<'PY'
import base64, json, sys
code, client, endpoint = sys.argv[1:]
said = json.loads(base64.urlsafe_b64decode(code + "=" * (-len(code) % 4)))
drive = said["gdrive"]
assert drive["client_id"] == client and drive["refresh_token"] and drive["root"], drive.keys()
assert drive["api_url"] == endpoint and drive["token_url"] == f"{endpoint}/oauth2/token", drive
assert said["master"]["encrypt"] and "password" not in said and "upload" not in said, said.keys()
PY
says=$(at_home a "$OMACLOUD" --config "$work/a.toml" web link --close --json 2>&1 >/dev/null | tail -n 1 || true)
echo "$says" | grep -q '"unsupported"' || { echo "web link --close wasn't refused as unsupported: $says"; exit 1; }
says=$(oc_tty a web link --keep 2>&1 || true)
echo "$says" | grep -q 'a web link needs a bucket or a Dropbox' || { echo "web link wasn't refused: $says"; exit 1; }
echo "web code, and web link refused: ok"

# 6. Rotation, as removing a computer with --rotate starts it, moves the
# repository to a new folder in Google Drive
join a r "$(oc_tty a devices join-code | grep '^omacloud-join-')"
oc a devices revoke "$(fingerprint r)" --rotate --yes >/dev/null
echo "after rotation" >"$A/docs/rotated.txt"
oc a sync >/dev/null
oc b sync >/dev/null
diff -r --no-dereference "$A" "$B"
echo "rotation: ok"

# 7. Leaving without Omacloud: rclone command printed, and export --to restores with plain restic
oc_tty a export | grep -q "restic -r rclone:gdrive:Omacloud/omacloud-e1" || { oc_tty a export; exit 1; }
if [ "${NO_RESTIC:-}" != 1 ] && command -v restic >/dev/null; then
  cmd=$(oc_tty a export --to "$work/copy" | sed -n '/^RESTIC_PASSWORD/,$p' | sed "s#<dir>#$work/restored#")
  bash -c "$cmd" >/dev/null
  [ "$(find "$work/restored" -name rotated.txt | wc -l)" = 1 ] || { echo "restic restored nothing"; exit 1; }
  echo "plain restic: ok"
else
  echo "plain restic: skipped, not installed"
fi

# 8. Lost computer: revokes the Google OAuth grant immediately, cutting off the
# stolen computer right away; remaining computer C re-authorizes with --here-only.
join a c "$(oc_tty a devices join-code | grep '^omacloud-join-')"
oc a sync >/dev/null
oc b sync >/dev/null
oc c sync >/dev/null
cp "$work/b.toml" "$work/b-stolen.toml"
fpb=$(fingerprint b)
at_home a with_oauth "$work/revoke.log" "$OMACLOUD" --config "$work/a.toml" --styled devices revoke "$fpb" --lost --yes
# stolen computer is cut off immediately
says=$(at_home b "$OMACLOUD" --config "$work/b-stolen.toml" sync --json 2>&1 >/dev/null | tail -n 1 || true)
echo "$says" | grep -q '"key_refused"' || { echo "stolen token still works: $says"; exit 1; }
# remaining computer C also needs --here-only after Google's grant-wide revoke
says=$(at_home c "$OMACLOUD" --config "$work/c.toml" sync --json 2>&1 >/dev/null | tail -n 1 || true)
echo "$says" | grep -q '"key_refused"' || { echo "old grant wasn't revoked for c: $says"; exit 1; }
at_home c with_oauth "$work/reauth-c.log" "$OMACLOUD" --config "$work/c.toml" --styled bucket set-key --here-only
oc c sync >/dev/null
oc a bucket status | grep -q "every computer switched" || { oc a bucket status; exit 1; }
echo "after the key change" >"$A/docs/rekeyed.txt"
oc a sync >/dev/null
oc c sync >/dev/null
diff -r --no-dereference "$A" "$C"
echo "lost computer: ok"

echo "gdrive sync: ok"
