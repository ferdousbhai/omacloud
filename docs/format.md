# Omacloud storage format

Byte-level specification of what an account stores, sufficient to locate, verify, and decrypt an account without Omacloud given storage access and a recovery code or device key. Rationale and threat model live in [design.md](design.md). Source pointers below are under `crates/` unless qualified. `scripts/restic-compat.sh` verifies upstream restic compatibility on every change.

## Conventions

- **Hex:** lowercase (`hex::encode`). Public key: 32 bytes (64 hex); signature: 64 bytes (128 hex); hash: 32 bytes (64 hex).
- **Keys:** Ed25519 (`ed25519-dalek` 3). Identified by lowercase hex public key (`devices.rs`, `public_hex`).
- **Hash:** SHA-256 (`sha2`), unless SHA-512 is stated.
- **JSON:** `serde_json` without `preserve_order`. `serde_json::Value` (`json!`) sorts keys; structs serialize in field declaration order. Compact (`to_vec`) unless stated. Escapes only `"`, `\`, and control chars; non-ASCII is raw UTF-8.
- **Sequence numbers:** 20-digit zero-padded decimal with `.json`, e.g. `heads/00000000000000000042.json` (`bucket.rs`, `BucketCoordinator::key`; `head.rs`, `DirCoordinator::path`). 1-based, contiguous except where tidying deleted old heads (section 4, step 4).

## 1. Layout

### Account root

A remote account is located by `RepoSpec` (`omacloud-core/src/repo.rs`): `opendal:s3`, `opendal:dropbox`, or `gdrive` (`gdrive.rs`), with options including `root` (`RepoSpec::under_root`: `<root>/<name>`):

- **S3 (R2, Hetzner, S3):** `bucket`, `endpoint`, optional `--root` (else bucket top).
- **Dropbox:** `root` defaults to `/Omacloud` inside the app folder (`Apps/Omacloud`).
- **Google Drive:** `root` defaults to `/Omacloud` in My Drive under `drive.file`.

```
<root>/
  config, keys/, data/, index/, snapshots/   restic repository, epoch 0
  omacloud-e1/, omacloud-e2/, ...            restic repositories, epoch n > 0
  omacloud-coordination/                     signed coordination records
  omacloud-links/<16 hex>                    transient sealed web link keys
  omacloud-inbox/<24 hex>                    sealed browser uploads
  omacloud-inbox/changed                     16 random raw bytes, updated after uploads
```

### Restic repositories

Plain restic repository format v2 (`vendor/rustic_core/src/commands/init.rs`, `ConfigFile::new(2, ..)`), created via `rustic_core` 0.13 (`repo.rs`, `RepoSpec::init`) with 64 MiB max packs and padding enabled. See the [restic repository spec](https://restic.readthedocs.io/en/stable/100_references.html#design). Patches (`vendor/rustic_core/OMACLOUD.md`):

- **Pack padding:** `config` sets `"pack_padding": true` (ignored by upstream restic). Each pack appends one unreferenced indexed random data blob (ID = SHA-256 of plaintext) sized to a Padmé length (`vendor/upstream-patches/0001-pack-padding.patch`).
- **`splice_tree`:** rewrites snapshot subtrees incrementally without changing snapshot format.

Epoch `n` lives at `root` for `n = 0`, `<root>/omacloud-e<n>` in buckets/cloud, or `<path>.e<n>` locally (`RepoSpec::for_epoch`). After rotation, `RepoSpec::destroy` removes only restic paths (preserving `omacloud-*`); delete protection may leave an old epoch temporarily (`State::leftover`). S3 and Dropbox omit pre-creating the 256 `data/` subdirs (`storage/mod.rs`).

**Snapshot tree (`sync.rs`, `Engine::push`):** `paths` names home; `hostname` is device name; top-level tree splices synced folders and `.omacloud/`:

| Tree path | Contents | Source |
|---|---|---|
| `Desktop/`, `Documents/`, ... | Synced home folders | `sync.rs` |
| `.omacloud/settings/<relpath>` | Shared settings files | `settings.rs`, `PREFIX` |
| `.omacloud/machines/<device key>/<relpath>` | Per-device backed-up-only settings | `settings.rs`, `MACHINES` |
| `.omacloud/merged/<group>/.../<doc>.json` | Merged docs (`chromium`, `wifi`) and conflict logs | `merged.rs`, `PREFIX`; `sync.rs`, `CONFLICTS` |
| `.omacloud/packages/<device name>.txt` | `# explicitly installed packages on <name>`, `[repo]`, `[foreign]` | `sync.rs`, `PACKAGES`; `main.rs`, `package_list` |
| `.omacloud/secrets/<device name>.sealed` | Root-sealed secrets bundle (section 3) | `sync.rs`, `SECRETS` |
| `.omacloud/choices/<device key>.json` | Device sync choices (section 2) | `sync.rs`, `CHOICES` |

### Coordination objects

Stored at `<root>/omacloud-coordination/` (`BucketCoordinator::beside`), or `/omacloud-coordination/` in `coordination_bucket` (same endpoint and key; used when the data bucket has object/bucket lock).

| Object | Contents | Write mode |
|---|---|---|
| `account.json` | Anchor | create-only |
| `devices/<seq:020>.json` | Device chain entry | create-only, next seq only |
| `heads/<seq:020>.json` | Head entry | create-only, next seq only; tidy deletes old ones |
| `epochs/<epoch+1:020>.json` | Epoch record (`epoch 0` = file `1`) | create-only, next seq only |
| `keys/<seq:020>.json` | Bucket key record | create-only, next seq only |
| `grants/<device key>-<epoch>.json` | Post-epoch device grant | overwrite |
| `requests/<device key>.json` | Join request | overwrite; deleted when handled |
| `synced/<device key>.json` | Bare JSON number: last synced head `seq` | overwrite, quiet |
| `key-acks/<seq>/<device key>` | Bare JSON `true` | overwrite, quiet |
| `changed` | 32 random hex chars | overwrite |
| `create-only-check` | Written twice and deleted by `init` | transient |

Create-only CAS uses `If-None-Match: *` (S3), add mode (Dropbox), or pre-generated Drive IDs via `files.generateIds` (`gdrive.rs`, `GdriveCoordinator::append_seq`: `account.json` `appProperties` carry `heads_next`, `devices_next`, `epochs_next`, `keys_next`, `changed_id`; each entry carries `appProperties.next_id`; duplicate ID returns 409 Conflict). Every mutating write (`create`, `put`, request removal) rewrites `changed`; `synced/` and `key-acks/` (`put_quietly`) do not.

**Log tailing (`bucket.rs`, `last_seq`):** for non-head logs, list zero-padded names, reject if `max_seq > count` (gap), then probe `seq+1, seq+2, ...` until missing. `heads/` allows gaps from tidying: `changed` carries an untrusted `h=<seq>` tip hint (`<nonce> h=<seq>`) so warm syncs find the tip with cheap Class B `GET`/`HEAD` (zero Class A `ListObjectsV2`, falling back to S3 `start-after` or Dropbox list if missing/stale), cold starts tail via `start-after` from `changed`/`synced/`, `heads_after` fast-paths `end == after + 1` or lists from `after`, and `head` verifies the highest head holds its own `seq`.

**Directory form (`DirCoordinator`, `head.rs`):** used by `init --provider folder` (`<folder>/Omacloud/{coordination,repo}`) and dev/tests. Same tree except: pretty-printed JSON (signatures rebuild canonical bytes), `synced/<device key>` has no `.json` suffix (plain decimal text), no `keys/`/`key-acks/`/`changed`, and create-only uses hard link from `.tmp-<pid>-<sha256 hex>`.

## 2. Records

All signed records sign canonical bytes rebuilt from known fields (section 3), never stored JSON bytes.

- **Anchor (`account.json`, `devices.rs::Anchor`):** `{"root":"<hex pk>"}` (unsigned hint; verified against recovery code or pinned `config.toml` `root`).
- **Device chain (`devices/<seq>.json`, `devices.rs::DeviceEntry`):** `action` is flattened:
  ```json
  {"seq":1,"prev":"","action":"add","device":"<pk>","name":"thinkpad","signer":"<pk>","sig":"<sig>"}
  {"seq":3,"prev":"<hash>","action":"revoke","device":"<pk>","signer":"<pk>","sig":"<sig>"}
  ```
  `seq` >= 1; `prev` = previous entry hash (`""` for 1); `name` on `add` only; `signer` = root or valid prior member.
- **Head (`heads/<seq>.json`, `head.rs::Head`):**
  ```json
  {"seq":42,"snapshot":"<restic id>","prev":"<hash>","devices":3,"epoch":1,"device":"<pk>","sig":"<sig>"}
  ```
  `devices` = verified device-chain length; `epoch` defaults to `0` (`#[serde(default)]`); `device` = signer.
- **Epoch record (`epochs/<epoch+1>.json`, `epoch.rs::EpochRecord`):**
  ```json
  {"epoch":1,"prev":"<hash>","head":57,"devices":4,"keys":{"<pk>":"<hex box>"},"snapshots":{"<old id>":"<new id>"},"signer":"<pk>","sig":"<sig>"}
  ```
  `epoch` >= 0 (`prev: ""`, `head: 0`, `snapshots: {}` for epoch 0); `head` = first head in this epoch; `keys` seals `EpochSecret` JSON to every member valid at `devices` plus root; `snapshots` maps old->new snapshot IDs.
  Plaintext `EpochSecret`: `{"password":"<28-char random_secret>","key":{"mac":{"k":"<b64 16B>","r":"<b64 16B>"},"encrypt":"<b64 32B>"}}` (`key` = rustic `MasterKey`).
- **Grant (`grants/<device>-<epoch>.json`, `epoch.rs::Grant`):**
  `{"epoch":1,"device":"<pk>","sealed":"<hex box>","signer":"<pk>","sig":"<sig>"}`
  Seals `EpochSecret` for a device added mid-epoch. `signer`: root or any device ever in the chain (`Grant::valid`).
- **Join request (`requests/<device>.json`, `devices.rs::JoinRequest`):**
  `{"device":"<pk>","name":"laptop","root":"<pk>","sig":"<sig>"}`
- **Bucket key record (`keys/<seq>.json`, `bucket_key.rs::KeyRecord`):** unchained; latest wins.
  `{"seq":2,"devices":4,"keys":{"<pk>":"<hex box>"},"signer":"<pk>","sig":"<sig>"}`
  Plaintext `Credentials` (untagged): `{"access_key_id":"...","secret_access_key":"..."}` or `{"refresh_token":"..."}`. Hosted accounts also mirror the current record to `omacloud.computer` (`PUT /api/storage/key`) with `seq: 0`.
- **Synced & key-acks:** `synced/<device>.json` = bare u64; `key-acks/<seq>/<device>` = `true`. Unsigned.
- **Choices (`.omacloud/choices/<device>.json`):** informational pretty JSON (`doorbell`, `files`, `folders`, `name`, `settings`; values `"sync"`, `"off"`, `"backup"`, etc.).
- **Web link (`omacloud-links/<16 hex>`, `bucket.rs::Links`):** sealed `WebCode` JSON (`main.rs::WebCode`):
  ```json
  {"v":2,"endpoint":"...","bucket":"...","root":"...","region":"auto","key":"...","secret":"...",
   "master":{"mac":{"k":"...","r":"..."},"encrypt":"..."},
   "upload":{"inbox":"omacloud-inbox","seed":"<b64url 32B>","endorsement":{"key":"<pk>","until":1795000000,"device":"<pk>","sig":"<sig>"}}}
  ```
  `root` and `master` are the current epoch's (`v: 1` used `"password"` instead of `"master"`, still accepted). Dropbox replaces bucket fields with `"dropbox":{"app_key","refresh_token","root"}`; Google Drive uses `"gdrive":{"client_id","client_secret"?,"refresh_token","root","token_url"?,"api_url"?}` (no web link, no `upload`). Links clear on next link, command exit, or > 10 min (`WEB_LINK_VALID` = 5 min presigned URL). URL (never stored): `https://omacloud.computer/#link=<b64url(seed)>.<b64url(address)>`.
- **Inbox item (`omacloud-inbox/<24 hex>`, `omacloud-web/src/upload.rs`, `inbox.rs`):** always under epoch 0 `root` (`Inbox::beside`). Sealed with current epoch master key. Plaintext: `u32 LE header_len || header JSON || file bytes` (`file bytes` empty for `v: 2` actions):
  - **`v: 1` upload (`upload.rs::make`):**
    ```json
    {"endorsement":{"key":"<pk>","until":1795000000,"device":"<pk>","sig":"<sig>"},"mtime":1794990000000,"path":"Documents/plan.md","sig":"<sig>","v":1}
    ```
    `mtime` (Unix ms) optional; `path` relative, non-empty, no `..`, no dot-prefixed component (`inbox.rs::safe`). Daemon never overwrites an existing file (`uploads.rs::save`).
  - **`v: 2` file-management action (`upload.rs::make_action`):**
    ```json
    {"endorsement":{"key":"<pk>","until":1795000000,"device":"<pk>","sig":"<sig>"},"op":"rename","path":"Documents/a.md","sig":"<sig>","to":"Documents/b.md","v":2}
    ```
    `op` is `"delete"`, `"rename"`, or `"mkdir"`. `to` is required for `"rename"` and omitted/empty for `"delete"` and `"mkdir"`. `path` (and `to` for `"rename"`) must pass `inbox.rs::safe_inside_folder` (`safe` with at least two components, so actions cannot touch a top-level synced folder root). Google Drive has no inbox.

## 3. Cryptography

### Key derivation and fingerprints

- **Recovery code -> root key (`devices.rs::root_key`):** 28 chars from `23456789abcdefghjkmnpqrstuvwxyz` (31 symbols, ~139 bits, displayed as 7 groups of 4 joined by `-`). Strip non-ASCII-alphanumerics, lowercase, require length 28:
  ```
  seed = SHA-256("omacloud-recovery-v1\n" || code)
  root = Ed25519 signing key from 32-byte seed
  ```
  No KDF stretching (entropy is the protection).
- **Device key:** random 32-byte Ed25519 seed stored as 64 hex chars in `~/.local/share/omacloud/device.key` (`head.rs::load_or_create_key`).
- **Fingerprint (`devices.rs::fingerprint`):** first 16 hex chars of `hex(SHA-256(ascii_hex_pk))`, grouped 4x4 (`3f2a-91c0-7be4-0d15`).

### Signatures and hash chains

Plain Ed25519 over domain-separated canonical bytes:

**Line form** (fields joined by `\n`, trailing `\n`, decimal numbers, unescaped):

| Record | Signed bytes | Source |
|---|---|---|
| Head | `omacloud-head-v3\n{seq}\n{snapshot}\n{prev}\n{devices}\n{epoch}\n{device}\n` | `head.rs`, `Head::signed_bytes` |
| Grant | `omacloud-grant-v1\n{epoch}\n{device}\n{sealed}\n{signer}\n` | `epoch.rs`, `Grant::signed_bytes` |
| Join request | `omacloud-join-v1\n{device}\n{name}\n{root}\n` | `devices.rs`, `JoinRequest::signed_bytes` |
| Upload key endorsement | `omacloud-upload-key-v1\n{key}\n{until}\n{device}\n` | `inbox.rs`, `Endorsement::signed_bytes` |
| Upload | `omacloud-upload-v1\n{path}\n{hex(SHA-256(content))}\n` | `inbox.rs`, `upload_signed_bytes` |
| Inbox action | `omacloud-inbox-v2\n{op}\n{path}\n{to}\n` (`{to}` is `""` unless `op == "rename"`) | `inbox.rs`, `action_signed_bytes` |

**JSON form** (compact `serde_json`, `sig` omitted, `domain` added):
- Device entry (`devices.rs`, declaration order, action flattened after `prev`): `{"domain":"omacloud-device-v1","seq":2,"prev":"...","action":"add","device":"...","name":"...","signer":"..."}` (no `"name"` for `"revoke"`).
- Epoch record (`epoch.rs`, declaration order; `keys`/`snapshots` are `BTreeMap`s): `{"domain":"omacloud-epoch-v1","epoch":1,"prev":"...","head":57,"devices":4,"keys":{...},"snapshots":{...},"signer":"..."}`.
- Bucket key record (`bucket_key.rs`, `json!` -> all keys sorted): `{"devices":4,"domain":"omacloud-bucket-key-v1","keys":{...},"seq":2,"signer":"..."}`.

Hash chain for device entries, heads, and epoch records (`hash()`):
```
hash = hex(SHA-256(signed_bytes || ascii_hex_sig))
```
Bucket key records are not hash-chained.

### Sealed boxes, secrets bundle, restic, web links, uploads

- **Sealing to Ed25519 key (`devices.rs`, `seal_to`/`open_with`; `crypto_box` 0.9 `seal`):** converts recipient Ed25519 pk via `to_montgomery` (`crypto_sign_ed25519_pk_to_curve25519`) and sk via `to_scalar_bytes` (first 32B of `SHA-512(seed)`). Format: `ephemeral_pk(32) || XSalsa20-Poly1305(ct || tag(16))`, nonce = `BLAKE2b-192(ephemeral_pk || recipient_pk)` (libsodium `crypto_box_seal_open` compatible). JSON fields hold lowercase hex; epoch and bucket-key records seal to all members valid at `devices` plus root (`DeviceChain::holders`).
- **Secrets bundle (`.omacloud/secrets/<device>.sealed`, `secrets.rs`):** raw sealed box (not hex) to **root** only. Plaintext (entries sorted by path, total <= 16 MiB `MAX_BYTES`):
  ```
  "omacloud-secrets-v1\n"
  repeat: u32 LE path_len || UTF-8 relpath (plain components) || u32 LE (mode & 0o7777) || u64 LE data_len || data
  ```
- **Restic encryption (`omacloud-web/src/lib.rs`):** `IV(16) || AES-256-CTR-Poly1305-AES(ct || MAC(16))` under 64-byte master key (`encrypt(32) || k(16) || r(16)`); `keys/` files encrypted via scrypt.
- **Web link sealing (`omacloud-web/src/link.rs`, `aes256ctr_poly1305aes` 0.2):**
  ```
  key64  = SHA-512("omacloud drive link 1" || seed)    # 32B random seed; no trailing newline (legacy label kept for compatibility)
  object = nonce(16) || AES-256-CTR-Poly1305-AES(key64, nonce, web_code_json)
  ```
- **Browser uploads & actions (`upload.rs`, `inbox.rs`, `uploads.rs`):** random Ed25519 session key endorsed by a member (12h for web links via `UPLOAD_KEY_VALID`; up to 1 year for hosted MCP). Browser signs the upload (`v == 1`) or action (`v == 2`) line, frames plaintext, and encrypts with the current epoch master key + random 16B nonce. Daemon accepts only if: decrypts with current epoch key; `v == 1` (upload) or `v == 2` (`op` in `"delete"`, `"rename"`, `"mkdir"`); `endorsement.sig` verifies under `endorsement.device`; `endorsement.device` is currently a member; storage object `last_modified <= until`; `sig` verifies under `endorsement.key`; and `path` (plus `to` for `"rename"`) is safe (`safe` for uploads, `safe_inside_folder` for `v == 2` actions).

## 4. Verifying an account by hand

1. **Root:** read `account.json`. With recovery code, derive root and verify equality; with device key only, verify against pinned `root` in `~/.config/omacloud/config.toml`.
2. **Device chain:** read `devices/1..N` with no gaps (`DeviceChain::push`): contiguous `seq`, `prev == prev_entry.hash` (`""` for 1), valid `sig` under `signer`, entry 1 is root `add`, `signer` is root or currently valid, `add` targets a never-added/never-revoked non-root key, `revoke` targets a valid key. `members_at(n)` = adds minus revokes through `n`.
3. **Epochs:** read `epochs/1..M` (`EpochChain::push`): `epoch` from 0, `prev` links hash, valid `sig`, `prev.devices <= devices <= chain.len()`, `signer` valid at `devices`.
4. **Heads:** read listed `heads/` (`head.rs::check_kept`): strictly increasing `seq`; if `seq == prev.seq + 1`, require `prev` hash link (`""` for 1); valid `sig` under `device`; monotonic `devices <= chain.len()`; monotonic `epoch`; `device` valid at `devices` (historical membership). Across gaps left by tidying, count a head only if `device` is valid *now* or hash-linked to a later counted head (`sync.rs::vouched_for`).
5. **Current head:** highest `seq` passing step 4 (`HeadTracker::advance`). A joining device checks only that latest head if its signer is valid now; otherwise runs all of step 4. If `head.epoch` lacks an epoch record, rotation is in flight (`EpochError::Pending`): retry. A returning device pins `state.json` (`heads.known`), refuses rollback/fork at `known`, checks contiguous hash links whenever `seq == prev.seq + 1`, and allows tidy gaps after `known` only when the tip is signed by a currently valid member (otherwise requires every head after `known` contiguously; cached in `state.heads.jsonl`, re-verified before use).
6. **Epoch key:** decrypt `keys[<your pk>]` in latest epoch record; if absent, verify `grants/<your pk>-<epoch>.json` (signer is root or any key ever in chain) and decrypt `sealed` (`EpochChain::secret`). Root is always in `keys`.
7. **Read snapshot:** open `<root>/omacloud-e<epoch>` (or `<root>` for 0) with `password` or `master`, verify snapshot file matches `head.snapshot` (restic names files by SHA-256). Map older heads' snapshot IDs forward through each subsequent epoch's `snapshots` map (`EpochChain::map`); snapshots past the 30-day window may be pruned.
8. **Bucket key record:** verify latest `keys/<seq>.json` signature, `devices <= chain.len()`, and `signer` valid at `devices` (`KeyRecord::verify`).

## 5. Versioning

- **Signed domains** (strict; no fallback to older versions): `omacloud-recovery-v1`, `omacloud-device-v1`, `omacloud-head-v3`, `omacloud-epoch-v1`, `omacloud-grant-v1`, `omacloud-join-v1`, `omacloud-bucket-key-v1`, `omacloud-upload-key-v1`, `omacloud-upload-v1`, `omacloud-inbox-v2`, `omacloud drive link 1`, and bundle magic `omacloud-secrets-v1\n`.
- **Explicit versions:** inbox header `v` (`1` for uploads, `2` for actions), web code `v` (`2`, with `1` accepted for legacy password codes), restic config `version` (`2`).
- `Head.epoch` defaults to `0` if absent.
- Unknown JSON fields are ignored (no `deny_unknown_fields`) and sit outside all signatures; readers must ignore them, and adding a signed field requires a new domain.

## Not specified here

- **Device names:** `init` rejects control chars since 0.0.33; readers should reject join requests containing `\n` (ambiguous in line form). Device entries (JSON form) are unaffected.
- **`doorbell` in choices** and `.omacloud/merged/` document schemas (`merged.rs`, `wifi.rs`, `chromium/`).
- **Snapshot `paths`:** absolute home path on the pushing computer.
- **Rotation write window:** `Coordinator::append_rotation` writes head and epoch record as two separate objects in buckets, so a reader may transiently see head `n` before epoch record `n`.
