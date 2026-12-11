#!/usr/bin/env bash
# Leaving without us works: two devices sync through omacloud, then upstream
# restic, knowing only the exported password, checks the repository and
# restores a folder identical to the devices'. Each device's home is a
# directory of the test's, and its Documents folder syncs.
#
#   scripts/restic-compat.sh [path/to/omacloud]
#
# RESTIC may name another restic command, e.g. a docker wrapper.
set -euo pipefail

OMACLOUD=${1:-target/debug/omacloud}
RESTIC=${RESTIC:-restic}
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
at_home() { local home=$work/${1^^}; shift; HOME=$home XDG_CONFIG_HOME=$home/.config XDG_DATA_HOME=$home/.local/share "$@"; }
oc() { local dev=$1; shift; at_home "$dev" "$OMACLOUD" --config "$work/$dev.toml" --styled "$@"; }
# what prints a secret (a new account's recovery code, export's password)
# prints only to a terminal: give it one (stderr shows there too)
oc_tty() {
  local dev=$1; shift
  at_home "$dev" env SHELL=/bin/bash script -qefc "$(printf '%q ' "$OMACLOUD" --config "$work/$dev.toml" "$@")" /dev/null </dev/null | tr -d '\r'
}
A=$work/A/Documents B=$work/B/Documents
mkdir -p "$A" "$B"

oc_tty a init --no-settings --repo "$work/repo" --coordinator "$work/coord" --device a >"$work/init.txt"
password=$(oc_tty a export | sed -n 's/^password: *//p')
recovery=$(sed -n 's/^recovery code: *//p' "$work/init.txt")
[ -n "$recovery" ] || { echo "no recovery code in init output"; exit 1; }
# b joins with the recovery code
OMACLOUD_RECOVERY_CODE=$recovery \
  oc b init --no-settings --repo "$work/repo" --coordinator "$work/coord" --device b >/dev/null 2>&1

mkdir -p "$A/docs/deep" "$B/src" "$A/empty/folder"
echo "from a" >"$A/docs/deep/a.txt"
head -c 3000000 /dev/urandom >"$A/blob.bin"
ln -s docs/deep "$A/link"
echo "from b" >"$B/src/b.rs"
chmod 755 "$B/src/b.rs"

oc a sync >/dev/null 2>&1
oc b sync >/dev/null 2>&1
oc a sync >/dev/null 2>&1
diff -r --no-dereference "$A" "$B"

restic_restore() { # repository password target
  RESTIC_PASSWORD=$2 $RESTIC -r "$1" --no-lock check --read-data
  RESTIC_PASSWORD=$2 $RESTIC -r "$1" --no-lock restore latest --target "$3"
  # Omacloud's own files (what each computer chose) restore beside yours
  diff -r --no-dereference "$A" "$3/Documents"
  [ "$(stat -c %a "$3/Documents/src/b.rs")" = 755 ]
}
restic_restore "$work/repo" "$password" "$work/restored"

# after a key rotation (a computer removed with --rotate): the export names
# the new repository and password, and the old repository is gone
OMACLOUD_RECOVERY_CODE=$recovery \
  oc r init --no-settings --repo "$work/repo" --coordinator "$work/coord" --device r >/dev/null 2>&1
fpr=$(at_home r "$OMACLOUD" --config "$work/r.toml" --quiet status | python3 -c 'import json, sys; print(json.load(sys.stdin)["this_device"]["fingerprint"])')
oc a devices revoke "$fpr" --rotate --yes >/dev/null 2>&1
echo "after rotation" >"$A/docs/rotated.txt"
oc a sync >/dev/null 2>&1
oc b sync >/dev/null 2>&1
diff -r --no-dereference "$A" "$B"
[ ! -e "$work/repo" ] || { echo "old repository still there"; exit 1; }
repo2=$(oc_tty b export | sed -n 's/^repository: *//p')
password2=$(oc_tty b export | sed -n 's/^password: *//p')
[ "$repo2" != "$work/repo" ] && [ "$password2" != "$password" ]
restic_restore "$repo2" "$password2" "$work/restored2"
echo "restic compatibility: ok"
