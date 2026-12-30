#!/usr/bin/env bash
# An account in storage Omacloud runs (`init --provider omacloud`): setting
# up is free up to 1 GB and asks for no payment, or with `--plan` waits for the
# subscription to be paid for; the site hands over a bucket and its key, the
# daemon keeps to the quota, and the recovery code alone gets back into it on a
# computer that has nothing else.
#
#   scripts/hosted-storage.sh [path/to/omacloud]
#
# On scripts/fake-s3.py for the storage and scripts/hosted/fake-site.py for
# omacloud.computer (two copies: the paid setup needs an account of its own),
# which need nothing installed.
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

printf 'key-one\nkey-two\n' >"$work/keys"
python3 "$here/fake-s3.py" "$work/s3-port" "$work/keys" hosted paying &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/s3-port" ] && break; sleep 0.1; done
s3=http://127.0.0.1:$(cat "$work/s3-port")
python3 "$here/hosted/fake-site.py" "$work/site-port" "$work/site" "$s3" hosted key-one secret-one &
pids+=($!)
python3 "$here/hosted/fake-site.py" "$work/site2-port" "$work/site2" "$s3" paying key-two secret-two &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/site-port" ] && [ -s "$work/site2-port" ] && break; sleep 0.1; done
OMACLOUD_SITE=http://127.0.0.1:$(cat "$work/site-port")
export OMACLOUD_SITE
SITE2=http://127.0.0.1:$(cat "$work/site2-port")
# nothing here may fall back on a key in the environment: the site gives it
unset OMACLOUD_SECRET_ACCESS_KEY OMACLOUD_RECOVERY_CODE OMACLOUD_JOIN_CODE
# and no browser or desktop notification is opened on the stand-in's payment or quota tests
export OMACLOUD_NO_NOTIFY=1
unset WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS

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
# A daemon pauses on a low, discharging battery; the test must not depend on the laptop's.
no_battery_pause() {
  sed -i 's/^pause_on_battery_below = .*/pause_on_battery_below = 0/' "$1"
  grep -qx 'pause_on_battery_below = 0' "$1" || fail "no battery threshold in $1"
}

# what isn't a plan, or names a bucket of one's own, is refused before anything is made
if oc a init --no-settings --provider omacloud --plan 2tb --device a 2>"$work/err"; then fail "a plan that isn't one was taken"; fi
grep -q "no plan is called 2tb" "$work/err" || fail "the plan refused isn't named: $(cat "$work/err")"
if oc a init --no-settings --provider omacloud --bucket mine --device a 2>"$work/err"; then fail "a bucket was taken with storage at Omacloud"; fi
if oc a init --no-settings --provider s3 --plan 100gb --device a 2>"$work/err"; then fail "--plan was taken without --provider omacloud"; fi
[ ! -e "$work/a/config.toml" ] || fail "a refused setup left a config"
[ ! -e "$work/site/keys-asked" ] || fail "a refused setup asked the site for storage"

# free: setting up asks for no payment, and says how much is free and how to get more
oc_tty a init --no-settings --provider omacloud --device a >"$work/init" 2>&1 || fail "setting up free storage failed: $(cat "$work/init")"
grep -q "free up to 1 GB" "$work/init" || fail "how much is free isn't said: $(cat "$work/init")"
grep -q "omacloud subscription plan 100gb" "$work/init" || fail "how to get more isn't said: $(cat "$work/init")"
if grep -q "/subscribe/" "$work/init"; then fail "free storage sent to a payment page: $(cat "$work/init")"; fi
grep -q "in bucket hosted" "$work/init" || fail "the account wasn't made in the site's bucket: $(cat "$work/init")"
code=$(sed -n 's/^recovery code: //p' "$work/init")
[ -n "$code" ] || fail "no recovery code was shown"
[ "$(stat -c %a "$work/a/config.toml")" = 600 ] || fail "the config with the bucket's key is readable by others"
at_home a "$OMACLOUD" --config "$work/a/config.toml" --json status | python3 -c '
import json, sys
data = json.load(sys.stdin)["data"]
storage = data["storage"]
assert storage == {"used": 0, "quota": 1000000000, "plan": "free"}, storage
assert data["folders"]["synced"] == [], data["folders"]["synced"]' || fail "init didn't note initial free storage with folders off"
oc a subscription | grep -q "free up to 1 GB" || fail "no subscription isn't said to be free storage: $(oc a subscription)"
oc a choose Documents sync >/dev/null || fail "adding Documents on free hosted storage failed"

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

# a second computer joins with a code, which makes it the same account at the site
join=$(oc_tty a join-code | grep '^omacloud-join-')
fp=$(OMACLOUD_JOIN_CODE=$join oc b init --no-settings --device b 2>&1 | sed -n "s/^this device's fingerprint: //p")
oc a devices approve "$fp" >/dev/null
oc b sync >/dev/null
[ "$(cat "$B/docs/a.txt")" = "kept at omacloud" ] || fail "the second computer didn't get the files"
cmp -s "$work/a/config.d/subscription.key" "$work/b/config.d/subscription.key" || fail "the second computer isn't the same account at the site"
no_battery_pause "$work/b/config.toml"

# full: the daemon stops pushing what changes here, names the plan that makes room, and still brings in what the
# others changed; `status` says how full, from what the daemon heard
echo 1200000000 >"$work/site/used"
at_home b "$OMACLOUD" --config "$work/b/config.toml" watch --poll 1 >"$work/b.log" 2>&1 &
daemon=$!
pids+=("$daemon")
for _ in $(seq 100); do grep -q "the storage at Omacloud is full" "$work/b.log" && break; sleep 0.2; done
grep -q "the storage at Omacloud is full (1.2 GB of 1 GB)" "$work/b.log" || fail "a full storage isn't said: $(cat "$work/b.log")"
grep -q "omacloud subscription plan 100gb\` makes room" "$work/b.log" || fail "a full free storage doesn't name the plan that makes room: $(cat "$work/b.log")"
at_home b "$OMACLOUD" --config "$work/b/config.toml" --json status | python3 -c '
import json, sys
storage = json.load(sys.stdin)["data"]["storage"]
assert storage == {"used": 1200000000, "quota": 1000000000, "plan": "free"}, storage' || fail "status doesn't say how full the storage is"
oc b status | grep -q "^used     1.2 GB of 1 GB (free" || fail "status doesn't say how full the storage is: $(oc b status)"
echo "made while full" >"$B/docs/held.txt"
echo "from a, while b is full" >"$A/docs/in.txt"
oc a sync >/dev/null
for _ in $(seq 150); do [ -e "$B/docs/in.txt" ] && break; sleep 0.2; done
[ -e "$B/docs/in.txt" ] || fail "a computer whose storage is full stopped bringing in the others' changes"
oc a sync >/dev/null
[ ! -e "$A/docs/held.txt" ] || fail "a computer pushed into storage that's full"
kill "$daemon"; wait "$daemon" 2>/dev/null || true

# not full, but short of room for what changed: that waits too, rather than go over the quota
echo 999999990 >"$work/site/used"
at_home b "$OMACLOUD" --config "$work/b/config.toml" watch --poll 1 >"$work/b.log" 2>&1 &
daemon=$!
pids+=("$daemon")
for _ in $(seq 150); do grep -q "doesn't fit in the room left" "$work/b.log" && break; sleep 0.2; done
grep -q "doesn't fit in the room left" "$work/b.log" || fail "what's too big for the room left isn't said: $(cat "$work/b.log")"
oc a sync >/dev/null
[ ! -e "$A/docs/held.txt" ] || fail "a computer pushed past the quota"
kill "$daemon"; wait "$daemon" 2>/dev/null || true
# with room again, what waited goes
rm "$work/site/used"
oc b sync >/dev/null
oc a sync >/dev/null
[ "$(cat "$A/docs/held.txt")" = "made while full" ] || fail "what waited for room never went"

# more is a subscription: the address to pay at, and the computers move to it by themselves
oc a subscription plan 100gb >"$work/sub"
grep -Eq "^ +$OMACLOUD_SITE/subscribe/[0-9a-f]{64}\?plan=100gb$" "$work/sub" || fail "no address to subscribe at: $(cat "$work/sub")"
grep -q "see the new plan within a minute" "$work/sub" || fail "a computer on free storage is sent to set up again: $(cat "$work/sub")"
oc a subscription plan 500gb >"$work/sub500"
grep -Eq "^ +$OMACLOUD_SITE/subscribe/[0-9a-f]{64}\?plan=500gb$" "$work/sub500" || fail "no address for 500gb: $(cat "$work/sub500")"
if grep -q -- 'plan 500gb' "$work/sub500"; then fail "500gb checkout still suggested plan 500gb: $(cat "$work/sub500")"; fi
touch "$work/site/paid"
oc a subscription | grep -q "^Subscribed (100 GB plan" || fail "the subscription plan isn't shown: $(oc a subscription)"

# ending the subscription is said to delete storage holding more than the free 1 GB, before the page that ends it
oc a subscription manage | grep -q "more than the free 1 GB, that storage is deleted" || fail "ending a subscription with storage doesn't say what goes: $(oc a subscription manage)"
oc a subscription manage | grep -q "omacloud export --to" || fail "ending a subscription with storage doesn't say how to keep the files"
oc b subscription manage | grep -q "that storage is deleted" || fail "the second computer can't see to the subscription"

# a bigger plan is a command away, and asks first
if oc a subscription plan 500gb </dev/null >/dev/null 2>"$work/err"; then fail "the plan was changed without being asked"; fi
[ ! -e "$work/site/plan" ] || fail "the site was told to change the plan before anyone agreed"
oc a subscription plan 500gb --yes | grep -q "now 500 GB of storage at \$9.99 a month" || fail "changing the plan isn't said"
[ "$(cat "$work/site/plan")" = 500gb ] || fail "the site wasn't told the new plan"
oc a subscription plan 100gb | grep -q "on the 100 GB plan already" || fail "the plan one is on isn't said"

# the daemon left the storage's key with the site, sealed for the account's computers
[ -s "$work/site/record" ] || fail "no computer left the storage's key with the site"
if grep -q secret-one "$work/site/record"; then fail "the key was left with the site unsealed"; fi

# the daily check took the keys back: syncing says what gives one, and no new key comes while it's over
grep -vx key-one "$work/keys" >"$work/keys.left"
mv "$work/keys.left" "$work/keys"
rm "$work/site/paid" "$work/site/record"
touch "$work/site/taken"
if oc a sync >/dev/null 2>"$work/err"; then fail "a computer synced with its key taken back"; fi
grep -q "omacloud subscription plan 100gb" "$work/err" || fail "a key taken back doesn't say what gives one: $(cat "$work/err")"
# subscribed: syncing gets a new key, left for the others, and a daemon takes that one and restarts into it
touch "$work/site/paid"
echo "key-three secret-three" >"$work/site/next-key"
echo key-three >>"$work/keys"
oc a sync >/dev/null 2>"$work/err" || fail "a computer didn't get back in once subscribed: $(cat "$work/err")"
grep -q key-three "$work/a/config.toml" || fail "the computer didn't keep its new key"
[ -s "$work/site/record" ] || fail "the new key wasn't left for the other computers"
asked=$(wc -l <"$work/site/keys-asked")
status=0
at_home b timeout 60 "$OMACLOUD" --config "$work/b/config.toml" watch --poll 1 >"$work/b.log" 2>&1 || status=$?
[ "$status" = 75 ] || fail "the daemon didn't restart into the key left for it ($status): $(cat "$work/b.log")"
grep -q key-three "$work/b/config.toml" || fail "the daemon didn't take the key left for it: $(cat "$work/b.log")"
[ "$(wc -l <"$work/site/keys-asked")" = "$asked" ] || fail "a computer asked for a key of its own, not the one left for it"
oc b sync >/dev/null || fail "a computer can't sync with the key left for it"

# every computer gone: the recovery code alone finds the storage again
if OMACLOUD_RECOVERY_CODE=AAAA-BBBB-CCCC-DDDD-EEEE-FFFF-GGGG oc x init --no-settings --provider omacloud --device x 2>"$work/err"; then
  fail "a recovery code that's nobody's got into storage"
fi
OMACLOUD_RECOVERY_CODE=$code oc c init --no-settings --provider omacloud --device c >/dev/null
oc c sync >/dev/null
[ "$(cat "$C/docs/a.txt")" = "kept at omacloud" ] || fail "the recovered computer didn't get the files"
# and it's the same account at the site, so the subscription is still its own
[ "$(sort -u "$work/site/keys-asked" | wc -l)" = 1 ] || fail "the recovered computer came to the site as someone else"

# a subscription that ended with what fits the free 1 GB: the recovery code gets back into it, free, and a plan named
# isn't taken for paid
rm "$work/site/paid"
if OMACLOUD_RECOVERY_CODE=$code oc d init --no-settings --provider omacloud --plan 100gb --device d 2>"$work/err"; then
  fail "storage was handed out for a plan that isn't paid for"
fi
grep -q "isn't paid for" "$work/err" || fail "an ended subscription isn't said: $(cat "$work/err")"
OMACLOUD_RECOVERY_CODE=$code oc d init --no-settings --provider omacloud --device d >/dev/null 2>"$work/err" || fail "the recovery code didn't get back into free storage: $(cat "$work/err")"
grep -q "free up to 1 GB" "$work/err" || fail "free storage got back into isn't said to be free: $(cat "$work/err")"

# a network that set up as many free accounts as it may today is told so, and nothing is made
touch "$work/site2/too-many"
if OMACLOUD_SITE=$SITE2 oc_tty p init --no-settings --provider omacloud --device p >"$work/err" 2>&1; then fail "a free account was set up past the day's limit"; fi
grep -q "try again tomorrow" "$work/err" || fail "the day's limit isn't said: $(cat "$work/err")"
[ ! -e "$work/p/config.toml" ] || fail "a refused setup left a config"

# a plan named, not paid for yet: setting up says where to pay and waits, and goes on by itself once it is (written
# as it comes: `tr` in on_tty would hold it back until the end)
at_home p env OMACLOUD_SITE="$SITE2" SHELL=/bin/bash script -qefc "$(printf '%q ' "$OMACLOUD" --config "$work/p/config.toml" init --no-settings --provider omacloud --plan 100gb --device p)" /dev/null </dev/null >"$work/init.raw" 2>&1 &
waiting=$!
pids+=("$waiting")
for _ in $(seq 100); do grep -q "/subscribe/" "$work/init.raw" && break; sleep 0.1; done
tr -d '\r' <"$work/init.raw" >"$work/init"
grep -Eq "^ +$SITE2/subscribe/[0-9a-f]{64}\?plan=100gb" "$work/init" || fail "setting up unpaid shows no address to pay at: $(cat "$work/init")"
grep -q "what is stored there is deleted" "$work/init" || fail "what ends with the subscription isn't said"
[ ! -e "$work/site2/keys-asked" ] || fail "a key was asked for before the subscription was paid for"
touch "$work/site2/paid"
wait "$waiting" || fail "setting up didn't go on once paid for: $(cat "$work/init.raw")"
tr -d '\r' <"$work/init.raw" >"$work/init"
grep -q "in bucket paying" "$work/init" || fail "the paid account wasn't made in the site's bucket: $(cat "$work/init")"
if grep -q "free up to" "$work/init"; then fail "paid storage was said to be free: $(cat "$work/init")"; fi
echo "storage at omacloud: ok"
