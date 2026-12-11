#!/usr/bin/env bash
# An account in storage Omacloud runs (`init --provider omacloud`): setting
# up waits for the subscription to be paid for, the site hands over a bucket
# and its key, and the recovery code alone gets back into it on a computer
# that has nothing else.
#
#   scripts/hosted-storage.sh [path/to/omacloud]
#
# On scripts/fake-s3.py for the storage and scripts/hosted/fake-site.py for
# omacloud.computer, which need nothing installed.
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
fail() { echo "$1"; exit 1; }

printf 'key-one\n' >"$work/keys"
python3 "$here/fake-s3.py" "$work/s3-port" "$work/keys" hosted &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/s3-port" ] && break; sleep 0.1; done
python3 "$here/hosted/fake-site.py" "$work/site-port" "$work/site" "http://127.0.0.1:$(cat "$work/s3-port")" hosted key-one secret-one &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/site-port" ] && break; sleep 0.1; done
OMACLOUD_SITE=http://127.0.0.1:$(cat "$work/site-port")
export OMACLOUD_SITE
# nothing here may fall back on a key in the environment: the site gives it
unset OMACLOUD_SECRET_ACCESS_KEY OMACLOUD_RECOVERY_CODE OMACLOUD_JOIN_CODE
# and no browser is opened on the stand-in's payment page
unset WAYLAND_DISPLAY DISPLAY

# each computer's home is a directory of the test's, its Documents the folder that syncs
at_home() {
  local home=$work/${1^^}; shift
  mkdir -p "$home/Documents"
  HOME=$home XDG_CONFIG_HOME=$home/.config XDG_DATA_HOME=$home/.local/share "$@"
}
oc() { local dev=$1; shift; at_home "$dev" "$OMACLOUD" --config "$work/$dev/config.toml" --styled "$@"; }
# what prints a secret prints only to a terminal: give it one
on_tty() { SHELL=/bin/bash script -qefc "$(printf '%q ' "$@")" /dev/null </dev/null | tr -d '\r'; }
oc_tty() { local dev=$1; shift; at_home "$dev" on_tty "$OMACLOUD" --config "$work/$dev/config.toml" "$@"; }
A=$work/A/Documents B=$work/B/Documents C=$work/C/Documents

# what isn't a plan, or names a bucket of one's own, is refused before anything is made
if oc a init --no-settings --provider omacloud --plan 2tb --device a 2>"$work/err"; then fail "a plan that isn't one was taken"; fi
grep -q "no plan is called 2tb" "$work/err" || fail "the plan refused isn't named: $(cat "$work/err")"
if oc a init --no-settings --provider omacloud --bucket mine --device a 2>"$work/err"; then fail "a bucket was taken with storage at Omacloud"; fi
if oc a init --no-settings --provider s3 --plan 100gb --device a 2>"$work/err"; then fail "--plan was taken without --provider omacloud"; fi
[ ! -e "$work/a/config.toml" ] || fail "a refused setup left a config"
oc a subscribe --plan 500gb | grep -Eq "^ +$OMACLOUD_SITE/subscribe/[0-9a-f]{64}\?plan=500gb$" || fail "no address to subscribe to a plan with storage at: $(oc a subscribe --plan 500gb)"

# not paid for yet: setting up says where to pay and waits, and goes on by itself once it is
# (written as it comes: `tr` in on_tty would hold it back until the end)
at_home a env SHELL=/bin/bash script -qefc "$(printf '%q ' "$OMACLOUD" --config "$work/a/config.toml" init --no-settings --provider omacloud --device a)" /dev/null </dev/null >"$work/init.raw" 2>&1 &
waiting=$!
pids+=("$waiting")
for _ in $(seq 100); do grep -q "/subscribe/" "$work/init.raw" && break; sleep 0.1; done
tr -d '\r' <"$work/init.raw" >"$work/init"
grep -Eq "^ +$OMACLOUD_SITE/subscribe/[0-9a-f]{64}\?plan=100gb" "$work/init" || fail "setting up unpaid shows no address to pay at: $(cat "$work/init")"
grep -q "what is stored there is deleted" "$work/init" || fail "what ends with the subscription isn't said"
[ ! -e "$work/site/keys-asked" ] || fail "a key was asked for before the subscription was paid for"
touch "$work/site/paid"
wait "$waiting" || fail "setting up didn't go on once paid for: $(cat "$work/init.raw")"
tr -d '\r' <"$work/init.raw" >"$work/init"
grep -q "in bucket hosted" "$work/init" || fail "the account wasn't made in the site's bucket: $(cat "$work/init")"
code=$(sed -n 's/^recovery code: //p' "$work/init")
[ -n "$code" ] || fail "no recovery code was shown"
[ "$(stat -c %a "$work/a/config.toml")" = 600 ] || fail "the config with the bucket's key is readable by others"

# its key at the site is left there sealed, for the recovery code
key=$(cat "$work/a/config.d/subscription.key")
python3 - "$work/site/recovery.json" "$key" <<'PY'
import json, re, sys
left, key = json.load(open(sys.argv[1])), sys.argv[2]
assert re.fullmatch(r"[0-9a-f]{64}", left["account"]), left
assert left["sealed"] and key not in json.dumps(left), "the key at the site was left unsealed"
PY

# had the site not taken it then, asking after the subscription leaves it
rm "$work/site/recovery.json" "$work/a/config.d/recovery-left"
oc a subscription >/dev/null 2>&1
[ -s "$work/site/recovery.json" ] || fail "what the recovery code needs wasn't left again"

mkdir -p "$A/docs"
echo "kept at omacloud" >"$A/docs/a.txt"
oc a sync >/dev/null

# ending the subscription is said to delete the storage, before the page that ends it
oc a subscription manage | grep -q "that storage is deleted" || fail "ending a subscription with storage doesn't say what goes: $(oc a subscription manage)"
oc a subscription manage | grep -q "omacloud export --to" || fail "ending a subscription with storage doesn't say how to keep the files"

# a second computer joins with a code, which makes it the same subscriber at the site
join=$(oc_tty a join-code | grep '^omacloud-join-')
fp=$(OMACLOUD_JOIN_CODE=$join oc b init --no-settings --device b 2>&1 | sed -n "s/^this device's fingerprint: //p")
oc a devices approve "$fp" >/dev/null
oc b sync >/dev/null
[ "$(cat "$B/docs/a.txt")" = "kept at omacloud" ] || fail "the second computer didn't get the files"
cmp -s "$work/a/config.d/subscription.key" "$work/b/config.d/subscription.key" || fail "the second computer isn't the same subscriber at the site"
oc b subscription manage | grep -q "that storage is deleted" || fail "the second computer can't see to the subscription"

# full: the daemon stops pushing what changes here, and still brings in what the others changed
echo 100000000000 >"$work/site/used"
# A daemon pauses on a low, discharging battery; the test must not depend on the laptop's.
for config in "$work/b/config.toml"; do
  sed -i 's/^pause_on_battery_below = .*/pause_on_battery_below = 0/' "$config"
  grep -qx 'pause_on_battery_below = 0' "$config" || fail "no battery threshold in $config"
done
at_home b "$OMACLOUD" --config "$work/b/config.toml" watch --poll 1 >"$work/b.log" 2>&1 &
daemon=$!
pids+=("$daemon")
for _ in $(seq 100); do grep -q "the storage at Omacloud is full" "$work/b.log" && break; sleep 0.2; done
grep -q "the storage at Omacloud is full" "$work/b.log" || fail "a full storage isn't said: $(cat "$work/b.log")"
echo "made while full" >"$B/docs/held.txt"
echo "from a, while b is full" >"$A/docs/in.txt"
oc a sync >/dev/null
for _ in $(seq 150); do [ -e "$B/docs/in.txt" ] && break; sleep 0.2; done
[ -e "$B/docs/in.txt" ] || fail "a computer whose storage is full stopped bringing in the others' changes"
oc a sync >/dev/null
[ ! -e "$A/docs/held.txt" ] || fail "a computer pushed into storage that's full"
kill "$daemon"; wait "$daemon" 2>/dev/null || true
# with room again, what waited goes
rm "$work/site/used"
oc b sync >/dev/null
oc a sync >/dev/null
[ "$(cat "$A/docs/held.txt")" = "made while full" ] || fail "what waited for room never went"

# a bigger plan is a command away, and asks first
if oc a subscribe --plan 500gb </dev/null >/dev/null 2>"$work/err"; then fail "the plan was changed without being asked"; fi
[ ! -e "$work/site/plan" ] || fail "the site was told to change the plan before anyone agreed"
oc a subscribe --plan 500gb --yes | grep -q "now 500 GB of storage at \$9.99 a month" || fail "changing the plan isn't said"
[ "$(cat "$work/site/plan")" = 500gb ] || fail "the site wasn't told the new plan"
oc a subscribe --plan 100gb | grep -q "on the 100 GB plan already" || fail "the plan one is on isn't said"

# every computer gone: the recovery code alone finds the storage again
if OMACLOUD_RECOVERY_CODE=AAAA-BBBB-CCCC-DDDD-EEEE-FFFF-GGGG oc x init --no-settings --provider omacloud --device x 2>"$work/err"; then
  fail "a recovery code that's nobody's got into storage"
fi
OMACLOUD_RECOVERY_CODE=$code oc c init --no-settings --provider omacloud --device c >/dev/null
oc c sync >/dev/null
[ "$(cat "$C/docs/a.txt")" = "kept at omacloud" ] || fail "the recovered computer didn't get the files"
# and it's the same account at the site, so the subscription is still its own
[ "$(sort -u "$work/site/keys-asked" | wc -l)" = 1 ] || fail "the recovered computer came to the site as someone else"

# a subscription that ended: the recovery code is told so
rm "$work/site/paid"
if OMACLOUD_RECOVERY_CODE=$code oc d init --no-settings --provider omacloud --device d 2>"$work/err"; then
  fail "storage was handed out for a subscription that ended"
fi
grep -q "isn't paid for" "$work/err" || fail "an ended subscription isn't said: $(cat "$work/err")"
echo "storage at omacloud: ok"
