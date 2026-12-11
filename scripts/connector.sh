#!/usr/bin/env bash
# The connector for agents, end to end without Cloudflare: an account in a
# stand-in S3 (fake-s3.py), the settings `omacloud agents connect` makes for a
# connector, and the connector's own modules run by node against that
# storage. It has to list, read and search what it was given and nothing
# else, read an earlier version, and write a file that a computer's daemon
# takes in over the one that's there, and turns away outside its folders.
# Then where it goes: a person's own Cloudflare account (with a token, or
# with leave asked in a browser and returned through the site), or with a
# subscription Omacloud's, each stood in for.
#
#   scripts/connector.sh [path/to/omacloud]
#
# Needs node and Rust's wasm32-unknown-unknown target.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
OMACLOUD=$(realpath "${1:-target/debug/omacloud}")
work=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT
fail() { echo "connector: $*" >&2; exit 1; }

scripts/build-connector.sh "$work/bundle"
echo key-one >"$work/keys"
python3 scripts/fake-s3.py "$work/port" "$work/keys" files &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/port" ] && break; sleep 0.1; done
endpoint=http://127.0.0.1:$(cat "$work/port")

on_tty() { SHELL=/bin/bash script -qefc "$(printf '%q ' "$@")" /dev/null </dev/null | tr -d '\r'; }
oc() { "$OMACLOUD" --config "$work/a.toml" --styled "$@"; }
connect() { on_tty "$OMACLOUD" --config "$work/a.toml" agents connect "$@"; }
export OMACLOUD_SECRET_ACCESS_KEY=secret-one
mkdir -p "$work/A/Notes/Shared" "$work/A/Private"
echo "first draft" >"$work/A/Notes/Shared/plan.md"
printf 'alpha\nthe needle is here\nomega\n' >"$work/A/Notes/Shared/haystack.txt"
echo "mine alone" >"$work/A/Notes/diary.md"
echo "not for agents" >"$work/A/Private/secret.md"
on_tty "$OMACLOUD" --config "$work/a.toml" init --no-settings --folder "$work/A" --provider s3 --endpoint "$endpoint" \
  --region us-east-1 --bucket files --access-key-id key-one --device a >/dev/null
oc sync >/dev/null 2>&1
echo "second draft" >"$work/A/Notes/Shared/plan.md"
oc sync >/dev/null 2>&1

# a connector is set up from a terminal, for a folder that's there
refused=$("$OMACLOUD" --config "$work/a.toml" agents connect Notes/Shared 2>&1 || true)
grep -q terminal_required <<<"$refused" || fail "the passphrase would print off a terminal: $refused"
export OMACLOUD_CONNECTOR=$work/bundle OMACLOUD_CONNECTOR_OUT=$work/settings.json
refused=$(connect Nowhere 2>&1 || true)
grep -q "isn't a folder here" <<<"$refused" || fail "a folder that isn't there was given: $refused"
shown=$(connect Notes/Shared)
grep -Eq '^ +([a-z0-9]{4}-){4}[a-z0-9]{4}$' <<<"$shown" || fail "no passphrase shown: $shown"
oc agents | grep -q "agents .* reads and writes Notes/Shared" || fail "the connector isn't listed: $(oc agents)"

# the settings alone open nothing: the keys in them are sealed under the
# passphrase, which isn't among them
sealed_only() {
	python3 -c 'import json, sys
settings = json.load(open(sys.argv[1]))
assert settings["sealed"] and not {"storage", "key", "upload", "passphrase"} & set(settings), "only sealed keys"' "$1"
}
sealed_only "$work/settings.json"
passphrase() { grep -Eo '([a-z0-9]{4}-){4}[a-z0-9]{4}' <<<"$1" | head -n 1; }
PASSPHRASE=$(passphrase "$shown")
export PASSPHRASE
if PASSPHRASE=aaaa-bbbb-cccc-dddd-eeee node scripts/connector/run.mjs "$work/bundle" "$work/settings.json" list_files >/dev/null 2>&1; then
	fail "another passphrase opened the connector's keys"
fi
call() { node scripts/connector/run.mjs "$work/bundle" "$work/settings.json" "$@"; }
# Run the read-only suite in one Node+WASM startup instead of 14 separate processes.
node scripts/connector/run.mjs "$work/bundle" "$work/settings.json" --batch <<'JSONL' >"$work/batch.out"
{"tool":"list_files"}
{"tool":"list_files","args":{"path":"Notes"}}
{"tool":"list_files","args":{"path":"Notes/Shared"}}
{"tool":"read_file","args":{"path":"Notes/Shared/plan.md"}}
{"tool":"read_file","args":{"path":"Notes/diary.md"}}
{"tool":"read_file","args":{"path":"Private/secret.md"}}
{"tool":"read_file","args":{"path":"../a.toml"}}
{"tool":"read_file","args":{"path":"Notes/Shared/../diary.md"}}
{"tool":"list_files","args":{"path":"Private"}}
{"tool":"search_files","args":{"query":"NEEDLE"}}
{"tool":"search_files","args":{"query":"diary"}}
{"tool":"search_files","args":{"query":"secret"}}
{"tool":"list_versions"}
JSONL
oldest=$(python3 - "$work/batch.out" <<'PY'
import json, sys
rows = [json.loads(line) for line in open(sys.argv[1])]
assert rows[0]["ok"] and rows[0]["text"].strip() == "Notes/", rows[0]
assert rows[1]["ok"] and rows[1]["text"].strip() == "Shared/", rows[1]
assert rows[2]["ok"] and any(l.startswith("plan.md ") for l in rows[2]["text"].splitlines()), rows[2]
assert rows[3]["ok"] and rows[3]["text"].strip() == "second draft", rows[3]
for i in range(4, 9):
    assert not rows[i]["ok"], f"outside access allowed at {i}: {rows[i]}"
assert rows[9]["ok"] and "Notes/Shared/haystack.txt:2: the needle is here" in rows[9]["text"].splitlines(), rows[9]
assert rows[10]["ok"] and "Nothing found" in rows[10]["text"], rows[10]
assert rows[11]["ok"] and "Nothing found" in rows[11]["text"], rows[11]
versions = [l for l in rows[12]["text"].splitlines() if l.strip()]
assert rows[12]["ok"] and len(versions) >= 2, rows[12]
print(versions[-1].split(" ", 1)[0])
PY
)
[ "$(call read_file "{\"path\":\"Notes/Shared/plan.md\",\"version\":\"$oldest\"}")" = "first draft" ] || fail "the first version reads wrong"

# what it writes, a computer takes in: over the file that's there, and new ones
# A daemon pauses on a low, discharging battery; the test must not depend on the laptop's.
for config in "$work/a.toml"; do
  sed -i 's/^pause_on_battery_below = .*/pause_on_battery_below = 0/' "$config"
  grep -qx 'pause_on_battery_below = 0' "$config" || fail "no battery threshold in $config"
done
"$OMACLOUD" --config "$work/a.toml" watch --poll 1 >"$work/watch.log" 2>&1 &
pids+=($!)
call write_file '{"path":"Notes/Shared/plan.md","content":"third draft, by an agent\n"}' | grep -q "^Sent Notes/Shared/plan.md" || fail "the write wasn't sent"
call write_file '{"path":"Notes/Shared/new/idea.md","content":"an idea\n"}' >/dev/null
if call write_file '{"path":"Notes/diary.md","content":"x"}' >/dev/null; then fail "a write outside the folder was sent"; fi
for _ in $(seq 300); do
  [ "$(cat "$work/A/Notes/Shared/plan.md")" = "third draft, by an agent" ] && [ -f "$work/A/Notes/Shared/new/idea.md" ] && break
  sleep 0.2
done
[ "$(cat "$work/A/Notes/Shared/plan.md")" = "third draft, by an agent" ] || { cat "$work/watch.log"; fail "the daemon didn't take the edit in"; }
[ "$(cat "$work/A/Notes/Shared/new/idea.md")" = "an idea" ] || fail "the new file didn't arrive"
[ ! -e "$work/A/Notes/Shared/plan (2).md" ] || fail "the edit landed beside the file, not over it"
[ "$(cat "$work/A/Notes/diary.md")" = "mine alone" ] || fail "a file outside the folder changed"
# and the version before is kept
for _ in $(seq 150); do call read_file '{"path":"Notes/Shared/plan.md"}' | grep -q "third draft" && break; sleep 0.2; done
call read_file '{"path":"Notes/Shared/plan.md"}' | grep -q "third draft" || fail "the edit never synced"
oc versions Notes/Shared/plan.md | grep -c . | grep -q '[3-9]' || fail "the versions before the edit are gone: $(oc versions Notes/Shared/plan.md)"

# a connector set up to read doesn't write
PASSPHRASE=$(passphrase "$(connect Notes/Shared --read-only)")
if call write_file '{"path":"Notes/Shared/plan.md","content":"x"}' >/dev/null; then fail "a read-only connector wrote"; fi
[ "$(call read_file '{"path":"Notes/Shared/plan.md"}')" = "third draft, by an agent" ] || fail "a read-only connector doesn't read"
unset OMACLOUD_CONNECTOR_OUT

# into a Cloudflare account, as a stand-in for its API sees it: the modules,
# the settings as a secret, its address turned on; and out again
python3 scripts/connector/fake-cloudflare.py "$work/cf-port" "$work/cf" &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/cf-port" ] && break; sleep 0.1; done
OMACLOUD_CLOUDFLARE_API=http://127.0.0.1:$(cat "$work/cf-port")
export OMACLOUD_CLOUDFLARE_API
# as installed: the modules are omacloud's own, and the reader comes from
# where the browser page is served, looked at first
unset OMACLOUD_CONNECTOR
mkdir -p "$work/site/old"
cp "$work/bundle/omacloud_web.wasm" "$work/site/"
printf '\0asm not the reader' >"$work/site/old/omacloud_web.wasm"
(cd "$work/site" && exec python3 -u -m http.server 0 --bind 127.0.0.1 >"$work/site-port" 2>&1) &
pids+=($!)
for _ in $(seq 50); do grep -q "port [0-9]" "$work/site-port" 2>/dev/null && break; sleep 0.1; done
site=http://127.0.0.1:$(sed -n 's/.*port \([0-9]*\).*/\1/p' "$work/site-port" | head -n 1)
refused=$(OMACLOUD_CLOUDFLARE_TOKEN=token-one OMACLOUD_WEB_URL=$site/old/ connect Notes/Shared 2>&1 || true)
grep -q "isn't the reader" <<<"$refused" || fail "a reader that isn't one was taken: $refused"
[ ! -e "$work/cf/upload.json" ] || fail "something was uploaded without the reader"
export OMACLOUD_WEB_URL=$site/
refused=$(OMACLOUD_CLOUDFLARE_TOKEN=wrong connect Notes/Shared 2>&1 || true)
grep -q "Cloudflare refused" <<<"$refused" || fail "a wrong token wasn't said: $refused"
[ ! -e "$work/cf/upload.json" ] || fail "something was uploaded with a wrong token"
export OMACLOUD_CLOUDFLARE_TOKEN=token-one
shown=$(connect Notes/Shared --name notes)
grep -q "https://omacloud-notes.me.workers.dev/mcp" <<<"$shown" || fail "the connector's address isn't shown: $shown"
python3 - "$work/cf" "$work/bundle" <<'PY'
import json, os, sys
log, bundle = sys.argv[1], sys.argv[2]
upload = json.load(open(f"{log}/upload.json"))
assert upload["script"] == "omacloud-notes", upload
meta = json.load(open(f"{log}/metadata.json"))
assert meta["main_module"] == "worker.js" and meta["compatibility_date"], meta
[binding] = meta["bindings"]
assert binding["type"] == "secret_text" and binding["name"] == "OMACLOUD", binding
settings = json.loads(binding["text"])
assert settings["folders"] == ["Notes/Shared"] and settings["write"] is True, settings
assert settings["sealed"] and not {"storage", "key", "upload"} & set(settings), "the keys rest sealed"
assert len(binding["text"]) < 5000, "a secret is at most 5 KB"
# the passphrase itself is nowhere in what's uploaded
assert "passphrase" not in settings and len(settings["passphrase_hash"]) == 64
for name in os.listdir(bundle):
    part = upload["parts"][name]
    assert part["size"] == os.path.getsize(f"{bundle}/{name}"), name
    assert part["type"] == ("application/wasm" if name.endswith(".wasm") else "application/javascript+module"), part
assert set(upload["parts"]) == set(os.listdir(bundle)) | {"metadata"}
assert json.load(open(f"{log}/subdomain.json")) == {"enabled": True}
PY
oc agents | grep -q "^notes  https://omacloud-notes.me.workers.dev/mcp" || fail "the connector isn't listed: $(oc agents)"
oc agents disconnect notes >/dev/null
[ "$(cat "$work/cf/deleted")" = omacloud-notes ] || fail "the connector wasn't deleted"
if oc agents | grep -q "^notes "; then fail "a removed connector is still listed"; fi

# with a subscription, Omacloud runs the connector: a stand-in for the site
# sees settings whose keys are sealed, and nothing goes to Cloudflare
python3 scripts/connector/fake-site.py "$work/site2-port" "$work/paid-site" &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/site2-port" ] && break; sleep 0.1; done
OMACLOUD_SITE=http://127.0.0.1:$(cat "$work/site2-port")
export OMACLOUD_SITE
# nobody who never ran `subscribe` has the site asked about them
oc subscription | grep -q "No subscription. Your own storage needs none" || fail "a subscription nobody started was looked up: $(oc subscription)"
oc subscribe | grep -Eq "^ +$OMACLOUD_SITE/subscribe/[0-9a-f]{64}\?plan=100gb$" || fail "no address to subscribe at: $(oc subscribe)"
oc subscription | grep -q "Not paid for yet" || fail "an unpaid subscription isn't said: $(oc subscription)"
# not paid for: it still goes to the person's own Cloudflare account
rm -f "$work/cf/upload.json"
connect Notes/Shared --name mine | grep -q "in your Cloudflare account" || fail "an unpaid subscription was used"
[ -e "$work/cf/upload.json" ] || fail "nothing went to the person's own Cloudflare account"
touch "$work/paid-site/paid"
rm -f "$work/cf/upload.json"
shown=$(connect Notes/Shared --name hosted)
grep -q "running at Omacloud" <<<"$shown" || fail "a paid subscription wasn't used: $shown"
grep -q "https://oc-test-hosted.omacloud.workers.dev/mcp" <<<"$shown" || fail "the hosted connector's address isn't shown: $shown"
[ ! -e "$work/cf/upload.json" ] || fail "a hosted connector also went to Cloudflare"
sealed_only "$work/paid-site/hosted-hosted.json"
# and those settings are a working connector, for the passphrase shown
PASSPHRASE=$(passphrase "$shown") node scripts/connector/run.mjs "$work/bundle" "$work/paid-site/hosted-hosted.json" list_files '{"path":"Notes/Shared"}' | grep -q '^plan.md ' \
	|| fail "the hosted connector's settings don't open the folder"
oc subscription | grep -q "^hosted  https://oc-test-hosted.omacloud.workers.dev/mcp" || fail "the subscription doesn't list its connector: $(oc subscription)"
oc subscription manage | grep -q "https://billing.stripe.com/p/test" || fail "no address to manage the subscription at"
connect Notes/Shared --name own --own-cloudflare | grep -q "in your Cloudflare account" || fail "--own-cloudflare went to Omacloud"
# none named: every folder that syncs (here one folder syncs whole: what's in it)
connect --name all >/dev/null
python3 -c 'import json, sys; f = json.load(open(sys.argv[1]))["folders"]; assert f == ["Notes", "Private"], f' "$work/paid-site/hosted-all.json" \
	|| fail "a connector with no folder named didn't get every folder that syncs"
oc agents disconnect hosted >/dev/null
[ "$(cat "$work/paid-site/removed")" = hosted ] || fail "the hosted connector wasn't taken down"

# with no token, leave is asked of Cloudflare in a browser: the command shows
# where to go, the sign-in comes back through the site to the port it waits
# on, and the token that buys is what uploads
unset OMACLOUD_CLOUDFLARE_TOKEN
export OMACLOUD_CLOUDFLARE_OAUTH=$OMACLOUD_CLOUDFLARE_API/oauth2 OMACLOUD_CLOUDFLARE_CLIENT=client-one
rm -f "$work/cf/upload.json"
# (what it says is read as it's said: `script -f` writes each line down at once)
SHELL=/bin/bash script -qefc "$(printf '%q ' "$OMACLOUD" --config "$work/a.toml" agents connect Notes/Shared --name asked --own-cloudflare)" \
	"$work/asked.out" </dev/null >/dev/null 2>&1 &
asking=$!
pids+=("$asking")
for _ in $(seq 100); do grep -q "oauth2/auth?" "$work/asked.out" 2>/dev/null && break; sleep 0.1; done
address=$(tr -d '\r' <"$work/asked.out" | grep -o "http://127.0.0.1:[0-9]*/oauth2/auth?[^ ]*" | head -n 1 || true)
[ -n "$address" ] || fail "no address to allow Omacloud at: $(cat "$work/asked.out")"
grep -q "scope=workers-scripts.admin" <<<"$address" || fail "more than editing Workers was asked for: $address"
curl -fsSL "$address" | grep -q "Omacloud is allowed" || fail "the sign-in didn't come back to the command"
wait "$asking" || fail "the command didn't finish once allowed: $(cat "$work/asked.out")"
grep -q "https://omacloud-asked.me.workers.dev/mcp" "$work/asked.out" || fail "the connector isn't up after the sign-in: $(cat "$work/asked.out")"
[ -e "$work/cf/upload.json" ] || fail "nothing was uploaded with the sign-in's token"

# An account in Google Drive also works through the connector: read, search and write into omacloud-inbox
: >"$work/gd-flags"
export OMACLOUD_GDRIVE_CLIENT_ID=gd-client OMACLOUD_GDRIVE_CLIENT_SECRET=gd-secret OMACLOUD_GDRIVE_REFRESH_TOKEN=gd-rt-1
python3 scripts/fake-gdrive.py "$work/gd-port" "$work/gd-flags" "$OMACLOUD_GDRIVE_CLIENT_ID" "$OMACLOUD_GDRIVE_CLIENT_SECRET" "$OMACLOUD_GDRIVE_REFRESH_TOKEN" &
pids+=($!)
for _ in $(seq 50); do [ -s "$work/gd-port" ] && break; sleep 0.1; done
gd_endpoint=http://127.0.0.1:$(cat "$work/gd-port")
export OMACLOUD_GDRIVE_API=$gd_endpoint OMACLOUD_GDRIVE_OAUTH=$gd_endpoint/oauth2
mkdir -p "$work/G/Notes"
echo "from google drive" >"$work/G/Notes/doc.md"
on_tty "$OMACLOUD" --config "$work/g.toml" init --no-settings --folder "$work/G" --provider gdrive --device g >/dev/null
"$OMACLOUD" --config "$work/g.toml" --styled sync >/dev/null 2>&1
export OMACLOUD_CONNECTOR=$work/bundle OMACLOUD_CONNECTOR_OUT=$work/gd-settings.json
gd_shown=$(on_tty "$OMACLOUD" --config "$work/g.toml" agents connect Notes)
PASSPHRASE=$(passphrase "$gd_shown")
export PASSPHRASE
[ "$(node scripts/connector/run.mjs "$work/bundle" "$work/gd-settings.json" read_file '{"path":"Notes/doc.md"}')" = "from google drive" ] \
  || fail "Google Drive connector didn't read the file"
sed -i 's/^pause_on_battery_below = .*/pause_on_battery_below = 0/' "$work/g.toml"
"$OMACLOUD" --config "$work/g.toml" watch --poll 1 >"$work/gd-watch.log" 2>&1 &
pids+=($!)
node scripts/connector/run.mjs "$work/bundle" "$work/gd-settings.json" write_file '{"path":"Notes/doc.md","content":"edited via gdrive connector\n"}' \
  | grep -q "^Sent Notes/doc.md" || fail "Google Drive connector didn't send the write"
for _ in $(seq 300); do
  [ "$(cat "$work/G/Notes/doc.md")" = "edited via gdrive connector" ] && break
  sleep 0.2
done
[ "$(cat "$work/G/Notes/doc.md")" = "edited via gdrive connector" ] || { cat "$work/gd-watch.log"; fail "Google Drive daemon didn't take the edit in"; }
echo "connector: passed"
