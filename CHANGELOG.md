# Changelog

## 0.0.59 (2027-01-02)

- The MCP server restarts into the new version after an update, as sync already did.
- The hosted remote MCP connect and manage screens now recommend `omacloud mcp code` ahead of your 28-character recovery code.

## 0.0.58 (2026-12-31)

- Cut the CLI to 14 top-level commands. `plan` replaces `subscription`, `conflicts` replaces `settings resolve`, `devices join-code|sign-out` replace the top-level forms, `choose --folders` and `choose <folder> remove` replace `folders`, `versions --deleted` replaces `deleted`, and `restore --machine|--packages` replace `restore-machine` and `packages`. Old forms fail with a `Try:` hint.
- A synced folder that is a Git repository without a remote keeps large and binary files out of its history: ignore rules in `.git/info/exclude`, a `pre-commit` hook (`GIT_ALLOW_LARGE=1` overrides it; a hook of your own is never replaced) and tighter `git gc` settings. A checkout with a remote keeps its own rules.
- Git history with a file over 1 MiB is not copied to `.git-bundles/`; the log names the file.
- `.git-bundles/` holds branches, tags and `HEAD`, no longer other computers' remote refs.
- Failures that were passed over in silence now stop or show:
  - The daemon stops, and systemd starts it again, when the edited ignore rules or config can't be read. It used to go on as if nothing were ignored, or with the old config.
  - A damaged copy of a synced settings document is left alone and shown in `omacloud status`. It used to be written over, which could undo other computers' changes.
  - `omacloud status` says when a folder's Git history could not be copied or joined (a file over 1 MiB, commits that conflict, a locked index), and the import is tried again at each sync.
  - Sync stops when the state another `omacloud` process wrote can't be read, and when the bucket is gone, which used to read as nothing new.

## 0.0.57 (2026-12-30)

- Hardened core engine (`omacloud-core`): Dropbox `presign_read` temporary links and UTF-8 `strip_root` boundary safety; keep-alive retries restricted to idempotent requests (never retrying `POST`/`PATCH` or conditional `If-None-Match` `PUT`); POSIX mode (`chmod`) change detection across rescan, cache diff, `changed_since`, and `base_file_unchanged`; single-folder and machine-own `held_diff` resolution; cross-username `$HOME`/`~/` normalization in travelling agent hooks; batched pre-generated Google Drive IDs with `409 Conflict` dedup and multi-duplicate removal; private `0700`/`0600` SSH/GPG restore backups; and control-character / empty-`to` checks on v2 inbox actions.
- Hardened CLI, daemon, and local MCP (`omacloud`): user/folder ignore files and deep `.nosync` checks across all MCP tools, FIFO-safe `search_files`, `systemctl enable` + `restart` for `omacloud-mcp.service`, and strict empty/missing/ambiguous `mcp revoke` ID validation; per-item inbox ingestion preventing head-of-line wedges, FIFO hangs, and overwrites of unreadable files; daemon unwatching removed folders, writing hosted markers before unit start, pausing package/quota/upgrade timers when paused, and filtering UDP doorbell wakeups to active peers; real peer counts in `status`, confirmed `restore-machine` package install (`--yes`), interval-aware `subscription plan` with error propagation, strict localhost Google Drive revoke URL parsing, and live `WAYLAND_DISPLAY` socket validation + `PATH` merge + child reaping for action notifications.
- Hardened hosted MCP, browser reader, and Worker (`omacloud.computer`): visible redirect-target display and `http://[::1]:*` form-action CSP on `/oauth/authorize`; Stripe webhook guards preventing `checkout.session.completed` from clobbering existing subscriptions while upserting returning/updated ones; streaming bounded blob reads and `MAX_WRITE_BYTES` checks in hosted MCP `restoreFile`; 50-page / 50,000-entry listing caps across S3, Google Drive, and Dropbox browser readers; and automatic pruning of pending folders/files once present in the snapshot tree.
- Fixed GTK4 desktop app (`omacloud-app`): attention-dot placement preserving narrow tab collapse and live language updates; weak references breaking GTK/Rc signal cycles; refresh gating for fast sync transitions, status races, and stopped-daemon state; bounded 2-worker folder-size scanning with cached failures and deferred `folders.more` scans; full-path `omacloud choose` targeting avoiding `~/settings`/`~/apps` collisions; home/`~` expansion and latest-request guarding in Version History and Export; preservation of custom CLI bandwidth/battery preferences; accurate 500 GB checkout/manage toasts; race-free `Stoppable` cancellation before `wait()`; and hosted-state tracking in `devices_key`.
- Fixed Omarchy bar widget, scripts, and docs: hid/guarded `Sync Now`/`Pause` and suppressed `paced_until` on sticky stops, refreshed relative timestamps on reopen, and switched conflict/noisy alerts to CLDR plural translations with headless Quickshell regression tests; switched `CONTRIBUTING.md` ARM image steps to `scripts/arch-arm-image.sh`, mapped it in `bin/check-changed`, removed dead `RUSTFLAGS` in `scripts/build-package.sh`, and refreshed `docs/format.md`, `docs/design.md`, and `SKILL.md`.
- Hardened core sync coordination and recovery: tail-verified `BucketCoordinator` head discovery and pre/post append race checks with 24h `heads_let_go` member grace; missing cached-directory expansion that preserves excludes, `.omacloudignore`, `.nosync`-held subtrees, and excluded cloud descendants; signed `KeyRecord::verify_current` and sequence checks on bucket key switches; monotonic `EpochChain` head floors; last-writer-wins pulls for internal `.omacloud/{packages,secrets,choices}` metadata; and persisted `pending_epoch` state for resumable key rotation.
- Hardened local MCP (`omacloud mcp`): recursive sandbox and symlink enforcement on subtree delete/rename, client-secret binding and `/oauth/register` rate limiting with active-grant eviction protection, bounded HTTP/1.1 framing/bodies with RAII concurrency limits and poison-safe locks, exclusive `flock` locking (`mcp/state.lock`) across daemon and CLI state updates, and CIMD SSRF protection with no-redirect HTTP, RFC 6890 IPv4/IPv6 pre/post-connect checks, bounded CIMD cache, and FIFO-capped CSRF tokens.
- Hardened hosted MCP, WASM reader, and Worker (`omacloud.computer`): per-vault `accountIdentityHash` with live vault verification on `/mcp/manage`, browser-RAM ECDH P-256 E2E encryption for pairing with dynamic CSP hashes and expired-record pruning, bounded scrypt cost/attempts and `unzstd` window/output limits in WASM, atomic D1 free-slot and CAS storage creation/rotation with 60s cooldown, and CAS refresh-token validation on revocation.
- Hardened GTK4 desktop app (`omacloud-app`): guarded preference switches against revert loops on CLI errors and moved `restore-machine` to non-PTY `--json` execution with cancellation, AUR counts, quoted `sudo` handoff, and `pacman` error extraction.
- Hardened packaging and release verification: forced `LC_ALL=C` (unsetting `LANGUAGE`) in `scripts/check-links.sh` and enforced exact `RELEASE_TAG=v<version>` pin checks in `scripts/release-ci.sh` and `scripts/verify-release.sh`.
- New-folder notifications now show **Yes** and **No** action buttons: **Yes** adds the folder straight to Omacloud, **No** leaves it local, and clicking the notification body opens Overview.
- Notification click actions (`omacloud open`, `xdg-open`, `omarchy-agent`) now pull the active graphical session environment from `systemd --user` when `omacloud.service` started before Wayland (fixing silent `Failed to open display` failures).
- Cut the CLI from 31 to 27 top-level commands so each change has one way: `sync pause`/`sync resume`, `web link`/`web code`, and `subscription plan <100gb|500gb>` replace `pause`/`resume`, `web-link`/`web-code`, and `subscribe --plan`. `choose <what> sync|off` replaces `settings on|off`, `folders add`, and the hidden `folders skip|unskip|exclude|include` and `settings skip|unskip`; choosing a folder of home not made yet makes it. Old forms get a `Try:` hint.
- Pinned `install.sh` initial release fetch to `v0.0.57`.

## 0.0.56 (2026-12-23)

- Added settings-first `omacloud restore-machine` (`pull_settings_first`): restores Omarchy settings, themes, AI skills, Chromium/Wi-Fi merged config, and package lists before walking home folders, runs `pacman` right away (without a redundant second sync), and streams large home folders in the background via `omacloud.service`.
- Added a Plan picker (`100 GB` or `500 GB` 14-day free trial with home folders ON by default, or `Free (1 GB)` with folders OFF) and a dismissible post-setup **Connect your AI** card in the GTK app.
- Added 20 free hosted remote MCP preview calls on any account (`omacloud.computer/mcp`), updated `omacloud.computer` with a 30s demo walkthrough, one-line installer, pricing cards, and refreshed share card, and replaced `"phone AI"` wording with clear remote MCP copy across CLI, GTK app, Worker, and docs.
- Pinned `install.sh` initial release fetch to `v0.0.56`.

## 0.0.55 (2026-12-23)

- Fixed Padmé padding repack churn in vendored `rustic_core` prune, enabled `fast_repack` with 24h orphan/delete cleanup, and added configurable retention via `omacloud prefs --keep-days <N>`.
- Synced shared `agent_skill.rs` progressive-disclosure references support, switched default branch references to `main`, and tightened README top-of-fold docs.
- Pinned `install.sh` initial release fetch to `v0.0.55`.

## 0.0.54 (2026-12-22)

- Added a 14-day free trial (first subscription, card upfront) on 100 GB ($3.99/mo or $39/yr) and 500 GB ($9.99/mo or $99/yr) plans, and bundled hosted 24/7 phone AI (`https://omacloud.computer/mcp`) into paid plans while keeping BYO storage sync, browser PWA, `/mcp/manage` revocation, and local `omacloud mcp` free and MIT-licensed.
- Updated `omacloud mcp approve` to authenticate existing subscriptions (for both Storage at Omacloud and BYO Drive/Dropbox/S3 subscribers) and added a 14-day free trial prompt in the desktop app's **Connect AI…** and setup flows.
- Reframed `omacloud.computer`, desktop welcome copy, and docs around single-machine encrypted Omarchy backup, 24/7 phone AI, and multi-machine sync.
- Enforced strict per-response and aggregate byte limits before buffering in both the browser WASM reader and hosted MCP reader (`web/bounded.js`).
- Pinned `install.sh` initial release fetch to `v0.0.54`.

## 0.0.53 (2026-12-19)

- Revalidated every entry of local subtrees on browser and MCP delete and rename against folder excludes, `.omacloudignore`, hidden/symlink guards, and the synced base snapshot, preserving excluded, ignored, local-only, and locally modified files without moving excluded files into sync scope.
- Replaced the OpenDAL, reqwest, and tokio networking stack with native `libcurl` HTTP and direct S3, Dropbox, and local storage backends, cutting dependency count and binary bloat.
- Pinned `install.sh` initial release fetch to `v0.0.53`.

## 0.0.52 (2026-12-19)

- Consolidated both hosted (`https://omacloud.computer/mcp`) and local (`omacloud mcp`) MCP servers from 9 tools to 6 (`list_files`, `read_file`, `search_files`, `file_history`, `write_file`, `manage_files`).
- Bounded coordination `heads/` and `state.heads.jsonl` to kept snapshots (~200-270 objects in steady state instead of growing unboundedly behind dormant devices): tidier election hands off past 48h offline (with 72h overdue takeover and 500-head chunked orphan cleanup), and waking devices cross tidy gaps cleanly when the tip is signed by a current member while still refusing rollbacks, forks, contiguous hash mismatches, and gaps ending on removed devices.
- Cut R2 Class A listing overhead on warm syncs, web reader opens, and remote MCP calls by carrying an untrusted `h=<seq>` tip hint in `changed` (0 Class A `ListObjectsV2` calls on steady-state syncs and MCP lookups; falls back cleanly to `synced/` + S3 `start-after`).
- Fast `omacloud mcp approve`: skips full blocking `sync()` before posting the approval envelope and prints immediate progress.
- Pinned `install.sh` initial release fetch to `v0.0.52`.

## 0.0.51 (2026-12-18)

- Hosted remote MCP (`https://omacloud.computer/mcp`): connect Claude (web, mobile, Claude Code), Gemini (web, mobile, Gemini CLI), and Codex / ChatGPT directly to encrypted R2, Dropbox, Google Drive, or S3 storage in WASM even when all computers are offline, with split-key OAuth 2.1 tokens (zero vault keys stored at rest in D1), signed inbox writes, and self-serve revocation at `/mcp/manage`.
- First-class OAuth 2.1 compatibility for Claude, Gemini, and Codex across both hosted and local MCP servers: RFC 8252 §7.3 loopback ephemeral-port CIMD matching, RFC 8707 `resource` indicator validation, full path-inserted `.well-known` discovery, and `GET /mcp` 401 discovery challenges.
- Short-code browser pairing (`omacloud mcp approve [CODE]` and desktop app **AI apps → Connect AI…**): `/oauth/authorize` and `/mcp/manage` display an ephemeral 8-character code and complete automatically in the browser once approved, with recovery code / `omacloud mcp code` paste fallback when away from your computer.
- Pinned `install.sh` initial release fetch to `v0.0.51`.

## 0.0.50 (2026-12-18)

- Built-in OAuth 2.1 Streamable HTTP MCP server (`omacloud mcp`): bind loopback (`127.0.0.1:7432`) behind your own HTTPS tunnel (`tailscale funnel` or `cloudflared tunnel`) to chat directly with synced files from Gemini, Claude, Codex, or ChatGPT on your phone. Supports PKCE + DCR + CIMD, 10-minute one-time pairing codes (`omacloud mcp pair`), `--pair-only` / `--read-only` modes, instant revocation (`omacloud mcp revoke`), strict sandboxing to synced folders, and local Recall semantic/OCR search when installed.
- Desktop app parity and UX polish: live sync progress, pause/resume, bar widget popover, tab indicators, zero-CLI conflict resolution, version history, preferences, and recovery flows.
- Browser PWA (`omacloud.computer`): head-first fast open, 30-day version history, optional PIN-encrypted session unlock, file actions (rename/mkdir/delete/restore), and background WASM worker decoding with virtualized file lists.
- Sync engine and efficiency upgrades: base-tree stat-cache, warm repo reuse, native D-Bus NetworkManager Wi-Fi reads, cached status, resumable pulls, compact, smoother moves/quotas, HTTP/2 + gzip, and reduced idle storage requests.
- Pinned `install.sh` initial release fetch to `v0.0.50`.

## 0.0.49 (2026-12-15)

- Automatic upgrade refreshes of `~/.agents/skills/omacloud/SKILL.md` now require an explicit opt-in
  marker (`.opted-in-by-omacloud`) written only by `omacloud skill install` (or
  `install.sh --with-skill`), so copies created by pre-0.0.48 default setup are never silently
  rewritten on upgrade.
- Pinned `install.sh` initial release fetch to `v0.0.49`.

## 0.0.48 (2026-12-15)

- Account setup (`omacloud init`) no longer auto-installs coding-agent instructions into
  `~/.agents/skills/omacloud` or links them into `~/.claude/skills`; agent skill registration is
  explicitly opt-in via `omacloud skill install` (or `install.sh --with-skill`).
- Minimal `omacloud.computer`: the first page is the headline, the install command, the app and the
  prices over a slow halftone cloud drawn in glyphs (`web/ambient.js`); **Open files** brings up a
  sheet instead of a form on the page, and whatever is said about opening shows in it at once.
- Pinned `install.sh` initial release fetch to `v0.0.48`.

## 0.0.47 (2026-12-14)

- Elevated tonal UI in the GTK app on upgraded `omui`: polarity-aware tonal surfaces, flush 1px hairlines, and calmer active states.
- Annual billing ($39/yr for 100 GB, $99/yr for 500 GB) across the Worker, CLI, GTK app, and web app.
- Abuse protections: daily 3x quota cap on paid buckets, global free-bucket cap, and R2 request-flood revocation.
- Obsidian web app redesign with refreshed vault views and share card.

## 0.0.46 (2026-12-14)

- Hardened Google Drive range downloads: `gdrive.rs` now validates `206 Partial Content`, exact
  `Content-Range` bounds, and `Content-Length` before reading, and enforces a streaming byte cap
  during body reads.
- Hardened `install.sh`: initial key fetch and package installation now use the pinned release tag
  (`v0.0.46`) before switching `/etc/pacman.d/omacloud*.conf` to signed latest releases for ongoing
  `omarchy update` (pass `--pin-release` to stay on this release), and coding-agent skill
  registration is now opt-in (`--with-skill` or `omacloud skill install`).

## 0.0.45 (2026-12-12)

- First-run setup leads with **Use Omacloud's Storage (1 GB free)**; on the free 1 GB tier,
  Omarchy settings start on and folders start off (showing each folder's size beside its switch)
  so large home folders don't stall day-1 sync.
- Hosted storage upgrades and feedback: `init --provider omacloud` writes initial storage standing
  immediately so Overview shows `Storage at Omacloud` right away; Overview shows both 100 GB
  ($3.99/mo) and 500 GB ($9.99/mo) plans (and lets 100 GB subscribers move up to 500 GB); the
  daemon checks every 15 seconds right after `omacloud subscribe` so a new plan takes effect within
  a minute instead of up to an hour, and notifies when storage fills up; `omacloud sync`,
  `subscribe` and `subscription` refresh storage standing and show the active plan.
- Faster sync engine: faster sync rescans, folder status, compiled settings manifest patterns, and
  parallel signature verification for head chains.
- Smoother app and browser reader: incremental per-tab rebuilds preserving scroll position, chunked
  Recently Deleted rendering, interned pack IDs and less DOM churn in Omacloud in a browser.
- Fixed the join-code dialog wording to match `I Already Use Omacloud`, refreshed
  `docs/overview.png`, and added root `preview.png` for the Omarchy plugin marketplace.

## 0.0.44 (2026-12-11)

- A computer whose key storage at Omacloud took back gets back in by itself: the daemon, or
  `omacloud sync`, takes the account's newest key from omacloud.computer, where a computer left
  it signed and sealed so only the account's computers open it, or asks for a new key once a
  subscription gives the storage room. Before, it had no way back in.
- With storage out of reach, as on Wi-Fi with no internet behind it, a command fails in about 25
  seconds, not 4 to 6 minutes: a connection is given up after ten seconds instead of the
  system's two minutes, and once connections have failed for ten seconds the storage counts as
  out of reach for half a minute, so requests fail at once instead of each being retried. The
  daemon tries again at its next look.
- Fewer requests to storage: the repository's config, read the first time, is kept with this
  computer's state, so a sync with nothing new makes 9 requests instead of 11; and
  `omacloud versions`, `deleted` and `restore` open the repository once instead of twice
  (`versions`: 11 requests instead of 15).
- `omacloud --help` lists the commands in the order they're needed, from setting up to the rare
  ones, each said in one line; `omacloud <command> --help` has the rest.

## 0.0.43 (2026-12-11)

- Storage at Omacloud is free up to 1 GB, with no subscription: `omacloud init --provider
  omacloud`, and Use Omacloud's Storage in the app, set it up with no payment page, and say what
  paying adds. `omacloud subscribe --plan 100gb` (100 GB for $3.99 a month, or `500gb` for
  $9.99) is the upgrade, and `init --plan` still subscribes first. The app's Overview shows how
  full the storage is, with Upgrade, or Manage for a subscriber; `omacloud status` carries it as
  `storage` (`used`, `quota`, `plan`), as the daemon last heard from the site, which it asks
  hourly. A storage-full warning names the plan that makes room. A change too big for the room
  left waits, as one into full storage does, so a computer never pushes the storage past its
  quota by itself; a delete still goes when it's full.
- A subscription that ends holding 1 GB or less now stays, as free storage, keys and all; one
  holding more is deleted as before. omacloud.computer checks free storage once a day and takes
  back the key of one holding more than three times its quota until a subscription gives it room,
  and lets one network set up 3 free accounts a day, keeping only a keyed hash of the address
  (an IPv6 address's /64), for a day.
- `omacloud init` syncs Omarchy settings unless given `--no-settings` (which replaces
  `--settings`), and starts the background sync itself: setting up from a terminal is one
  command, as in the app.
- The bar widget, added from the marketplace where Omacloud isn't installed, says so, and a
  click opens the install instructions.
- The app has four tabs: Recovery is now the end of Keys. "What each computer keeps" is gone,
  and the Recall row shows only where Recall is installed.
- Offline, `status` answers with what this computer last heard and `"offline": true` instead
  of failing, so the app shows its pages with a note rather than nothing. `status` carries the
  daemon's own line (`daemon_says`: paused on battery, storage full, waiting to be approved),
  which the app shows as the bar does.
- The app opened again goes to the page asked for, and refreshes when brought to the front and
  each minute while it is. Setup waiting for a payment can be cancelled, and the payment page
  opened again. A computer removed from the account says so, instead of offering Start.
- A quieter daemon: it wakes for file changes only (not reads), looks for browser uploads once
  a minute, and keeps less memory (`MALLOC_ARENA_MAX=2`). `folders list` no longer syncs, and a
  command run beside the daemon keeps the address other computers ring it at.
- `omacloud init` names every missing option for a provider at once.
- Release builds are about 15% smaller.
- Faster, lighter sync:
  - A computer joining pulls big files a few at a time: its first pull peaked at 1.3 GB of
    memory and now stays near 300 MB, and the daemon hands memory back after each sync.
  - Files already in place are compared by hashing them here instead of downloading the other
    copy: a computer whose files were copied over joins in 0.75 s instead of 4 s, with no
    conflict copies.
  - A sync after 1,000 new files takes under a second instead of 50.
  - A sync asks pacman only when packages changed, and needs fewer round trips to storage.
  - A computer joining reads only the newest version's record, and tidying deletes the records
    of versions it let go.
- A new computer's Omarchy settings that were never changed take the account's edits instead of
  waiting to be resolved.
- A folder taken out of the cloud or brought back while the background sync runs stays that way: the
  command's change of this computer's state no longer races the daemon's sync, and `status` never saves
  over a sync in progress.
- A folder switched in the app or with `omacloud folders` is followed by the running background sync at once
  (it watches the config), so the command returns without syncing beside it. A sync made for a folder
  choice doesn't count against the pace for folders that keep changing.
- The connector for agents that aren't on your computers is gone: `omacloud agents` (`connect`,
  `disconnect`), the connector omacloud.computer ran for subscribers, and the legacy `connector`
  plan. It served neither keeping your files, settings, agents and keys the same on every
  computer nor daily sync. Your agents' instructions, skills and settings still sync, and a
  browser still uploads through the inbox. Google Drive accounts no longer look at an upload
  inbox each minute, since only the connector wrote to one. A connector you put in your own
  Cloudflare account keeps reading what it was given until you delete its Worker
  (`omacloud-agents` by default); what it uploads is turned away.
- `omacloud mount` is gone, and with it the need for `fuse3`: it showed every file read-only,
  and served neither the headline nor daily sync. `omacloud versions`, `deleted` and `restore`
  still bring back any version, beside the file or over it.
- The daemon looks for Ctrl-C or a stop once an hour instead of each second; either still wakes
  it at once.
- Omacloud in a browser no longer stays signed in or signs in with a passkey (Stay Signed In,
  Sign In With a Passkey, Use on My Other Devices, Forget This Device), and has no Recently
  Deleted or Put Back: they served neither the headline nor daily sync. Opening it with a web
  link or code, browsing, Photos, Recents, downloads and uploads stay. The page deletes what Stay
  Signed In kept in a browser the next time it opens there. `omacloud browsers` is gone, `status`
  lists no browsers, and omacloud.computer keeps no passkeys. `omacloud deleted` and `restore`,
  and Recently Deleted in the app, still bring back a deleted file.
- Omacloud in a browser opens half a second sooner: a web code or link carries the repository's
  key instead of its password, so the page works out no password. Older codes still open, and
  what `omacloud export` prints opens again (the page couldn't read its unquoted values).
- Omacloud in a browser is at omacloud.computer itself, a redirect sooner. Links to
  omacloud.computer/files, web links among them, still open: it sends there.
- Omacloud in a browser opens an account in Google Drive, with the code `omacloud web-code`
  prints: browse, Photos, Recents and downloads. It doesn't upload there, and Google Drive
  has no web link.
- Omacloud in a browser shows an account with a long history much sooner: it no longer reads all
  of it before showing your files (on a slow line, 2.3 seconds became 0.5 with 200 versions).
- `omacloud rotate` and `omacloud device-key` are gone. Removing a computer with
  `devices revoke --rotate` (or `--lost`) still moves to a new key, and `status` still shows this
  computer's fingerprint.
- `omacloud invite` is gone, and a join code with no account in it (what it printed) starts
  none: each person sets up their own account with `omacloud init` in a bucket made for them.
- `omacloud recovery split` and `recovery combine` are gone: keep a copy of the recovery code with
  someone you trust. Shares given out before still rebuild the code with an earlier version, so
  they stay as secret as the code.
- `init --folder`, syncing one folder whole, is gone: a computer syncs folders of home, Desktop,
  Documents and Pictures to start, and `--folders` or `omacloud folders` chooses them. A computer
  set up the old way is told to run `omacloud init` again, which keeps its config aside; its
  files stay where they are. Setting up again no longer clears what the old Omacloud network
  left in the data folder.

## 0.0.42 (2026-12-10)

- Google Drive (including Google One) as storage: `omacloud init --provider gdrive` (or Set Up
  With Google Drive in the app) asks Google only for the `drive.file` scope — the `Omacloud`
  folder it creates, and nothing else in your Drive — and encrypts everything before it leaves.
  Works with the CLI, daemon, GTK app, `omacloud mount`, `omacloud agents connect`, `omacloud
  export` (through rclone or direct download), and lost-computer revocation (`devices revoke
  --lost`). Built-in sign-in passes token exchanges and refreshes through
  `omacloud.computer/google/token` (stateless, keeping nothing) so no OAuth secret lives in the
  source tree; setting `OMACLOUD_GDRIVE_CLIENT_ID` and `OMACLOUD_GDRIVE_CLIENT_SECRET` talks
  straight to Google instead.
- Folders kept by another sync (`.nosync`, such as iCloud for Omarchy's `~/Documents/Notes`,
  `~/Documents/Reminders` and `~/iCloud Drive`) stay off by default, and can now be turned on per
  computer without leaving iCloud: `omacloud choose Documents/Notes sync`, `omacloud choose
  "iCloud Drive" sync`, or under **Other syncs** in the app's Overview. Other computers with
  `.nosync` keep those folders off so two syncs don't fight, `.nosync` and `.icloud-notes/` never
  sync, and a folder added on another computer no longer pulls over a local `.nosync` folder.

## 0.0.41 (2026-12-10)

- Move from iCloud works with iCloud for Omarchy 0.17.0, whose one command is `icloud`: the app
  asks `icloud leave`, or `icloud-session leave` where only an older iCloud for Omarchy is
  installed. Before, the app looked for `icloud-session` alone, so with 0.17.0 the menu would be gone.
- Ask an Agent, on the notification that a file keeps changing, no longer puts the file's name
  in what the agent is asked. A name can say anything, instructions to the agent among them, and
  Omarchy starts the agent without asking before it acts. The agent now reads the file from
  `omacloud status --json`, by when it was found, told that a file's name is data. The
  notification still names the file, but no longer makes a command of it.
- The installer's opening comment no longer shows a download piped into a root shell: it points
  at the README's install command, which has root check the installer's SHA-256 and run that same
  file. The install command names this release's installer.

## 0.0.40 (2026-12-04)

- A computer keeps the history of versions it has checked, and fetches only the newer ones. It
  read the whole history, a request for each version, every time the daemon started (waking,
  upgrading) and once a day, on every computer: about 23,000 requests each time on an account
  with 23,000 versions, most of what an idle account cost.
- A file that keeps changing (more than ten pushes in an hour: a log, a cache, an app's state)
  now goes up at most every 30 minutes, while everything else syncs as before. You're notified
  once, and the notification can hand it to Omarchy's coding agent to find what writes it and ask
  you whether to stop syncing it; `omacloud status` lists it for any agent. One such file once
  made 3,000 versions a day.
- Older versions thin out, as Time Machine's do: every version from the last day stays, then the
  last of each hour for a week, then the last of each day, up to the 30 days kept. What an account
  stores no longer grows with how often files change.
- The count of an account's versions in a day, which slows pushes past 200, survives a restart.
- Storage at Omacloud: the site now reads how full the storage is. The query was refused by
  Cloudflare, so a full storage was never noticed.

## 0.0.39 (2026-12-04)

- Storage at Omacloud: 100 GB for $3.99 a month, or 500 GB for $9.99, with nothing to set up at a
  provider. `omacloud init --provider omacloud` (or Use Omacloud's Storage in the app) opens the
  payment page and sets up once it's paid for. Your computers read and write the storage directly,
  encrypted as everywhere else; the recovery code alone gets back in. When the storage is full,
  changes made here wait and others' still come in; `omacloud subscribe --plan 500gb` makes room.
  When the subscription ends, the storage is deleted, which is said before it can be ended.
- The subscription includes Omacloud running the connector for agents. The connector alone ($4) is
  sold no more; a subscription that has it goes on as it is.

## 0.0.38 (2026-12-04)

- A folder that keeps changing is pushed in batches: five pushes go at once, then one every
  three minutes while the changes keep coming. A file written every second (a log, a build)
  made a version every few seconds, each a dozen requests to the storage and a sync on every
  other computer.
  An account past 200 versions in a day pushes every fifteen minutes, and past 400 every hour.
- A computer no longer syncs again to hear its own push: it knows the change marker it wrote.
- The subscription is $4 a month.
- A computer whose clock is off (just after waking, before it's set again) no longer says the storage
  refused its key: the storage turned its requests down for their time, which is said as that and
  goes away by itself. The refused-key notice says what to do for a bucket or for Dropbox, not both.
- `omacloud agents connect` with no folder gives the agent every folder that syncs.

## 0.0.37 (2026-12-01)

- Every request to the storage has a deadline. None had one, so a request on a connection that
  died (a laptop changing networks) was waited on forever: the daemon stopped syncing until it
  was restarted, and a command hung.
- One sync at a time on a computer: `omacloud sync` run while the daemon was pulling made
  conflict copies of files neither had changed. It now waits for the other.
- The bar widget is asked for again when Omarchy's shell doesn't know it yet, and a start that
  couldn't show it no longer counts as shown.
- An agent's instructions for every project (`~/.claude/CLAUDE.md`, Codex's, Gemini's,
  Antigravity's, opencode's and pi's `AGENTS.md` or `GEMINI.md`, and Omarchy's
  `~/.agents/AGENTS.md`, which wasn't kept at all) are each computer's own unless you say
  otherwise: backed up from it, not written on another. They synced before, so one computer's
  instructions replaced another's. Each computer keeps the file it has; `omacloud
  restore-machine --from <computer> --replacing` brings one to the computer taking its place.
  To share one, `omacloud choose ~/.claude/CLAUDE.md sync` on each computer that should have
  the same.
- Saved Wi-Fi networks from another computer are added. None ever was: NetworkManager's editor
  asks before saving a new network that joins by itself, the question went unanswered, and
  nothing was saved ("NetworkManager refused N change(s)").
- `init --folders` says what it decides: the usual folders of home. Any other folder the account
  syncs comes to a new computer too.

## 0.0.36 (2026-11-28)

- A computer speaks to omacloud.computer only for someone who asked: 0.0.35 asked it whether you
  subscribe on every `agents connect`, and to forget passkeys on every change of keys, once a
  web link had ever been made. Now only after `omacloud subscribe`, and only when a browser left
  a passkey with the site.
- Forget This Device no longer leaves a passkey's note at omacloud.computer behind when the
  device can't be opened first: it says to open it, then forget.
- A promotion code can be entered when subscribing.

- `omacloud agents connect` no longer needs an API token for your own Cloudflare account: it
  opens Cloudflare in your browser, you pick the account and press Authorize. Cloudflare's
  screen says Workers Admin, the narrowest it offers that can put a Worker up; Omacloud touches
  only its own connector and keeps nothing. A token, which can be narrower, still works
  (`OMACLOUD_CLOUDFLARE_TOKEN`), and is what a computer with no browser uses.

## 0.0.35 (2026-11-28)

- `omacloud subscribe` says first who doesn't need it: with Cloudflare's Workers Paid plan a
  connector goes in your own account, free. The subscription costs what that plan does, and is
  for not having a Cloudflare account to look after. The payment page says so too.
- Signing in with a passkey on any device is free, and no longer part of the subscription. It's
  a choice on the device: once it stays signed in, press Use on My Other Devices. Only then does
  omacloud.computer keep what the passkey sealed. A device that stayed signed in under 0.0.34
  did this without being asked: Forget This Device, then Stay Signed In again, undoes it.

## 0.0.34 (2026-11-28)

- A subscription, $5 a month: `omacloud subscribe`. With it Omacloud runs your connector for
  agents (`omacloud agents connect Documents/Notes` needs no Cloudflare account), and a passkey
  opens your files in a browser on any device, with no code from a computer: Stay Signed In on
  a device opened with a link, then Sign In With a Passkey anywhere. `omacloud subscription`
  shows where it stands, `omacloud subscription manage` ends it. Everything else stays free,
  and without a subscription nothing of yours reaches a server of Omacloud's.
- A connector's keys rest sealed under its passphrase, wherever it runs: its settings alone
  open nothing, and the keys are opened only once an agent signs in with the passphrase. Connect again to get this for a connector set up with 0.0.33.
- omacloud.computer opens on your files: a code from a computer, a passkey, or the command to
  install. What Omacloud is and how it works is in the README.

## 0.0.33 (2026-11-27)

- Omacloud is made for your AI agents. Setting up or joining an account installs the agent
  skill, which now walks an agent through whole jobs: getting back a file, working out why a
  computer isn't syncing, moving to a new computer, adding a family member. It's a plugin for
  Claude Code and Codex too (`/plugin install omacloud --marketplace ferdousbhai/omacloud`).
- What Claude Code remembers of each project syncs, and so do Antigravity's instructions,
  skills, workflows, hook scripts and MCP servers.
- An account can live in a folder on a drive or a NAS: `omacloud init --provider folder --path
  <folder>`, or A Drive or NAS under Use My Own Storage in the app. A drive that isn't plugged
  in is left alone until it's back.
- The name Omacloud Drive is gone: your files in a browser are at omacloud.computer/files, the
  commands are `omacloud web-link` and `omacloud web-code`, and a code starts `omacloud-web-`.
  The old address, commands and codes no longer work: make a new code with `omacloud web-code`.
- An agent that isn't on your computers (claude.ai, one on a phone) can read and write folders
  you name, through a connector in your own Cloudflare account: `omacloud agents connect
  Documents/Notes`. Only if you set it up; that account then holds the keys, and it
  needs Cloudflare's Workers Paid plan. docs/cloud-agents.md says what it trades.
- A phone can stay signed in to your files in its browser: press Stay Signed In once it's open,
  and it opens from then on with its fingerprint or face, with no new code. Your computers list
  the browsers that do (Devices in the app, `omacloud browsers`), and removing a lost one changes
  your keys, as for a lost computer.
- A computer's name is one line of text: `init` refuses one with a line break in it.
- docs/format.md says what is in the storage, record by record.
- The app has the look of the other Omarchy apps and follows your theme as you switch it. It
  no longer needs libadwaita. In a narrow window its pages are icons in the header, in place
  of the bar at the bottom.
- Computers meeting for the first time ask about fewer settings: where one computer's file is
  the other's with lines added, the longer one is taken and the replaced one kept in the
  settings backups. Anything else that differs still waits for you.
- Claude Code's output styles and pi's keybindings sync with the other agent settings.
- In the app, Enter after the recovery code goes on to restoring a computer's secrets.
- In the app, Enter after the last four characters of a new recovery code closes it, as the button does.
- The keyboard stays on the button or switch you used when the app's page updates after it.
- The app has keyboard shortcuts: Ctrl+Q and Ctrl+W, Ctrl+1 to Ctrl+5 for its pages, Ctrl+R to
  sync now, and a key for each page's main action. The README lists them.
- Closing the app's window while it is still doing something (setting up, removing a computer)
  no longer cuts that short: the app stays, without a window, until it is done.
- `omacloud` exits 0 when it did what was asked and 1 when anything failed, as Omarchy's
  commands do; it used 1 to 5. A failure now goes to stderr, so stdout only ever holds a
  result: piped or with `--json` it is `{"ok":false,"error":{…}}` on one line, whose new
  `kind` (`usage`, `setup`, `not_found`, `unavailable`, `error`) is the class the exit code
  gave. `code` is unchanged. `omacloud watch` keeps its exit codes for systemd.
- The app's launcher entry has Omacloud's own cloud as its icon.
- The bar widget shows a daemon that has just started at once, where it could take half a
  minute, and no longer wakes every half minute to look.
- The app speaks the language picked in Omarchy (Setup > Region > Language) and follows a
  switch while it is open; for now it ships in English only. Sizes, counts and dates are
  written as the language writes them. What the command line says stays English; the app
  shows its well-known failures in its own words. The bar widget's words are translatable too.
- `?` or F1 in the app shows every keyboard shortcut.
- One name: `omacloud open [page]` opens the app, and the launcher entry, its icon and the
  window's class are all `omacloud` (they were `com.ferdousbhai.Omacloud`). The window's own
  program moved to `/usr/lib/omacloud/omacloud-app`; the `omacloud-app` command still opens
  it. A Hyprland window rule that matched the old class needs `class:^(omacloud)$` now.
- The app's Back Up a Settings File Only asks through the desktop's file chooser, and says so
  in the window when the chooser can't be shown.

## 0.0.32 (2026-11-19)

- A folder holding a file named `.nosync` stays on its computer: what another sync keeps there
  (iCloud for Omarchy's Notes, Reminders and iCloud Drive) is never synced twice. Take the file
  out and the folder joins your other computers' copies, deleting nothing.
- A folder that comes back into sync is looked at on disk even when the cloud never had it.
- Move from iCloud… in the app's menu (with iCloud for Omarchy installed): Notes, Reminders,
  iCloud Drive or Photos handed to Omacloud, for good, after you type `leave`.
- The installer accepts only the one pinned signing key, and writes its Omarchy hook as you.

## 0.0.31 (2026-11-18)

- No more `~/Omacloud`: the app's Browse is gone, and every folder you sync, Work as much
  as Documents, is synced where it is. `omacloud mount` still shows every file read-only
  for those who want it, in a folder you name.

## 0.0.30 (2026-11-17)

- A computer that synced a change rings your other computers, over Tailscale or the
  local network, and they fetch it within a couple of seconds instead of at their
  next look. Nothing but "changed" is sent, and only your computers can read it.
- Your computers ask your storage far less often. One that hears all the others'
  doorbells looks only twice a day and on waking, as they tell it when to look; their
  greetings say which version they have, so a missed ring is made up within 20
  seconds. Otherwise it looks every
  ten seconds while things change, backing off to every fifteen minutes, and at once
  when it wakes from sleep.
- The daemon no longer wakes every second while idle: its own reads of a folder
  woke it to read the folder again.

## 0.0.29 (2026-11-17)

- `omacloud choose` shows what syncs on every computer of the account, and
  `omacloud choose <what> sync|backup|off` changes it on this one: for a folder, a group
  of settings or one settings file. Backup keeps a file, with its versions, from this
  computer only (a `CLAUDE.md` that only makes sense on one laptop, say). The app shows
  the same under Devices, a row per computer that opens to everything it keeps.
- The app's Overview lists every folder together under Folders, your own beside
  Documents and the rest: they always worked the same.
- Settings about one computer are backed up: its monitors, `hyprland.lua`, autostart,
  touchpad, the bar's plugins and Claude Code's `settings.local.json`, never written on
  another. A setting changed on two computers can also be settled as Keep Each.
- `omacloud restore-machine --from <computer> --replacing` brings that computer's
  backed-up settings to the one taking its place, for 30 days after it was removed too.

## 0.0.28 (2026-11-14)

- The skill for coding agents (`omacloud skill install`) covers what 0.0.27 added: drive
  links and who runs them, uploads from a browser, and the cloud in Omarchy's bar. The
  README, the contributor guide and the site's pages say the same.

## 0.0.27 (2026-11-14)

- A notification says when files arrive from another computer: how many, from which one,
  and where. A click opens the folder.
- Omacloud Drive in a browser opens on a home page, as iCloud's site does, with Drive, Photos
  (every picture in your synced folders), Recents (what changed last, from any folder) and
  Recently Deleted (files deleted in the last 30 days, to look at or download).
- Uploading from the browser: after signing in with a drive link, Upload (or dropping files
  on a folder) sends them to your account. The browser encrypts each file and leaves it in
  your bucket; one of your computers takes it in within about a minute and syncs it, and the
  page then shows it. A computer takes in only files signed with a key one of your computers
  vouched for when it made the link, so the bucket's key alone can't put a file on them. The
  bucket's rule needs `PUT` added for this (docs/providers.md). Put Back, in Recently
  Deleted, returns a deleted file the same way.
- Omacloud Drive in a browser opens an account kept in Dropbox too, with a drive link or a
  drive code, uploads included. Nothing to set up at Dropbox.
- Grok's and Copilot's hooks sync like the other agents': a file in their hooks folder goes
  to your other computers when every hook in it runs something that's there too.
- Omacloud shows in Omarchy's bar: a cloud that's ticked when everything is in step, turning
  while it syncs, dimmed when paused or not running, and red when something needs you. A
  click opens Omacloud. The daemon puts it there once; `omacloud bar off` takes it out and
  `omacloud bar on` puts it back.

## 0.0.26 (2026-11-13)

- A drive link opens Omacloud Drive in a browser with nothing typed or pasted. In the app,
  Open on a Phone shows a code for the phone's camera; `omacloud drive-link` draws the same
  code in a terminal and prints the link. A computer leaves the drive code in your bucket,
  sealed, for five minutes, and the link carries what opens it in the part of an address no
  server is sent. Closing the dialog, pressing Enter or `omacloud drive-link --close` ends it
  sooner. For an account in a bucket.

## 0.0.25 (2026-11-11)

- `omacloud drive-code` prints one line that signs you in to Omacloud Drive in a browser
  (omacloud.computer/drive/), for an account in a bucket. It has no spaces, so a terminal's
  wrapping can't break a copy of it. The page still takes what `omacloud export` prints.
- `omacloud export` says why its command names `AWS_` variables whoever your provider is:
  restic reads any S3 storage's key from them.
- The site serves Omacloud Drive at omacloud.computer/drive/: your files in a browser,
  read from your own bucket and decrypted there, under a policy that loads only the
  site's own code. The home and privacy pages say what it does with what you enter.

## 0.0.24 (2026-11-11)

- Settings sync takes only what's yours. Hooks and plugins other programs install
  into AI agents (herdr's, keep-going's) stay with the computer they're installed
  on, as does a skill a product manages. Your own skills in `~/.agents/skills` now sync, with opencode's
  and pi's instructions, commands and prompts, the night light's hours and Omarchy's
  About text. What stopped syncing stays where it is on every computer.
- A hook syncs when what it runs does: its command names no file (as keep-going's
  package now registers, `keep-going hook <host>`), or only files that sync, like a
  script of yours in `~/.claude/hooks`. Hooks that run a program's install or a
  checkout stay on their computer. For Claude Code, Gemini, Antigravity, Codex and
  Cursor. pi's device id stays on each computer too.
- Web apps installed through Omarchy follow you, with their icons; removing one
  removes it everywhere. Other programs' launchers stay.
- Your Omarchy theme follows you: changed on one computer, it's set on the others
  (`omacloud settings skip theme` keeps a computer on its own).
- One row for AI agents under What syncs: Codex's and pi's settings no longer have
  a row of their own, and are mentioned there only when something needs attention.
- The app's Overview tells the folders apart: Omarchy folders (Documents, Pictures
  and the rest every Omarchy computer has), and Omacloud Drive, the folders of your
  own, with Add a folder from your home and Browse. Every File is now Omacloud Drive.
- A first slice of web access, not yet on omacloud.computer: a static page (`web/`)
  that lists and downloads an account's files from its S3 bucket, decrypting in the
  browser with `crates/omacloud-web` compiled to WebAssembly. It opens with what
  `omacloud export` prints; the bucket needs a CORS rule allowing the page to read.

## 0.0.23 (2026-11-11)

- **Storage is a bucket of your own again; the Omacloud network is gone.** The
  network had too few computers to keep a backup safely, and a household on one
  connection counted as one place. `omacloud init` now takes `--provider r2`,
  `hetzner` or `s3`, and checks that the bucket can hold an account.
- `omacloud invite` starts someone else's own account in a bucket you made for
  them: family and friends, each with a recovery code only they hold.
- `omacloud bucket set-key` and `bucket status`, to cut off a lost computer.
- `omacloud export` prints the restic command that restores from the bucket.
- Removed with the network: `node`, `gateway`, `republish`, credits, and share links
  (`share`, `shares`, `unshare`, `receive`).
- **Dropbox is back:** `omacloud init --provider dropbox`, or Set Up With Dropbox in the
  app, with one click in the browser and nothing to paste. It uses Omacloud's own Dropbox
  app only, reaching only its `Apps/Omacloud` folder. `bucket set-key` allows it again
  and revokes the old token once every computer has switched. Dropbox accounts from
  before 0.0.18 still need setting up again, as their app is gone.
- Change what syncs at any time, and a running `watch` follows. A folder that comes
  back loses nothing: before, what changed while it was off could overwrite the
  cloud, delete others' new files or undo their deletes.
- Adding a folder takes one click: a new folder in your home brings a notification
  offering to sync it, the app lists every other folder of home with a switch, and
  `omacloud folders add` takes a path (`~/Work`) as well as a name. `folders list`
  and `status` report those folders as `more`.
- `omacloud folders exclude` and `include` choose subfolders; `folders remove` takes a
  folder out of the cloud, leaving every computer's files alone; `settings skip` and
  `unskip` choose groups of settings; `folders list` reports sizes.
- `input.lua` and the bar's `shell.json` stay on each computer: touchpads differ, and
  some bar plugins only run on one kind of computer.
- A computer on the network says so and asks to be set up again: `omacloud init`
  with a bucket keeps the old config aside, deletes what the network left on the
  computer (others' encrypted blobs, up to the space it gave, and its keys for the
  network), and uploads the files that are on the computer. Version history isn't carried over. To keep it, run `omacloud export
  --to <folder>` with 0.0.22 before upgrading.

## 0.0.22 (2026-10-30)

- The installer keeps omacloud's pacman repository through Omarchy's ARM
  updates: the update replaced everything under `[omarchy]`, where the
  repository's Include had been appended, so computers stopped receiving
  updates. Rerun the install one-liner once to fix a computer that already
  has the old hook.

## 0.0.21 (2026-10-29)

- Releases publish the signing key with its user ID, and refuse to publish
  one without: 0.0.20's first key had none, so pacman-key couldn't sign it
  and fresh installs failed.
- omacloud.computer's pages forbid framing, sniffing and referrers and ask
  for HTTPS only, and the Worker answers only at omacloud.computer, with no
  workers.dev address or preview URLs.
- The Omarchy recipe no longer holds a release back for a day, as in
  omacom/omarchy-pkgs#778.

## 0.0.20 (2026-10-20)

- Holders before this version charge by other rules (ahead, or for every
  month begun), so a computer on this version takes them for cheats and
  moves its copies elsewhere: upgrade every computer and seed together.
- Copies placed between renewals were let go after their free first week,
  as renewals came monthly: data uploaded in the week after a renewal
  could be lost. Renewals now come daily; holders charge at month ends
  shared by every blob, so a holder bills an account once a month however
  often it renews, and an owner refuses any charge between month ends;
  shares likewise. What a holder may charge is counted from when that
  holder was last renewed, so one left unpaid or out of reach for a day
  isn't taken for a cheat the next. A share that ends is taken down, and a
  payment that fails no longer stops renewing and repairing everything
  else.
- A computer records the version it stands on as soon as it pulls, so
  tidying keeps it even if the rest of that sync fails; a sharded object
  is repaired from holders counted bad for a missed renewal when the good
  ones don't suffice; a key rotation's leftovers are deleted with their
  own key (they were looked for with the current one, and never found).
- A holder counts a token given twice once; renewals go 10,000 copies a
  request; a renewal after a lease ran out pays for the lease and not the
  grace since, so a computer back after months renews normally, and the
  grace is for blobs paid for; a holder's credits are banked a batch at a
  time; a repair that can't place enough new holders keeps the entry that
  still reads, and an owner allows for what a holder may still be owed on
  a copy a repair placed back on it; a holder refuses a copy stored again
  that it's about to let go; renewal dates are kept per bucket, so a key
  rotation starts them afresh; a month end between asking and paying is
  topped up rather than taken for cheating. A holder paid is counted as
  renewed, so one that takes tokens and asks again is held to what it has
  earned since, and a computer's first renewal of a copy allows what it
  could have earned since it was stored, not a longest lease. A holder
  with a copy left out of a renewal keeps its old date, so it isn't
  flagged for charging for that copy the next day; a re-store a moment
  after a store is no longer refused as about to be let go. A repair that finds no new holder keeps the
  old one named instead of dropping a copy; a round in which no holder
  answers is this computer offline, not every holder failing; a copy
  records when it was stored, so an upload landing after another
  computer's renewal isn't taken for overcharging.
- Tidying is done by the lowest-key computer among those standing on a
  version from the last 30 days, so one no longer used but never removed
  doesn't stop it, and it keeps the versions the history names (not one a
  lost push left behind); coordination logs are read in pages, and an answer cut short is an
  error rather than an empty one.
- Turning settings sync on or off, or changing the space given, restarts
  a running daemon into it (it kept the old choice until the next login);
  a starter grant that falls short of a payment is kept, not lost;
  `unshare` without the Worker leaves the take-down to the daemon; a
  merged bookmarks note no longer shows a literal `{ME}`.
- A Worker that lost an account answers its reads as empty, so the
  account's computers fill it again (they read their own copy and never
  noticed); joining with a code for no account says so at once (exit 3,
  `no_account`); `init` takes the recovery and join codes only from
  `OMACLOUD_RECOVERY_CODE` and `OMACLOUD_JOIN_CODE`, never as flags.
- A holder that stops answering no longer hangs a store or a read; a
  holder's answer to a large upload it didn't take (held already, or
  full) is no longer lost as a transport error.
- With home's folders synced, `versions` and `restore` find settings, and
  they and `deleted` find files in a folder named in another language
  (`~/Dokumente`) or added on another computer; `deleted` lists only what
  syncs here; `folders add` and `skip`, and `init --folders`, take a
  folder by its name here (`Bilder`) as the account's (`Pictures`);
  `status` and `folders` list skipped folders as `{name, path}`, with
  where each lives here, which the app shows;
  undoing crossed bookmark moves brings back a folder the other side
  deleted, rather than losing what was in it; a key rotation copies the
  versions of a verified history; tidying picks the latest version by the
  history's order, not a computer's clock; an account whose repository
  can't be made is no longer left half created.
- `restore` writes the version aside and moves it into place once it's
  whole, so a download that fails, or a sync meanwhile, never leaves a
  half-written file in place of the one restored over.
- A read-only file whose content matched no longer fails every sync;
  `receive` won't write through a file or link already at its destination.
- A holder's credits no longer get stuck: a token spent before buys
  nothing but no longer sinks the rest of its batch at the Worker, and
  deposits go 100 at a time. A deposit whose answer was lost is asked
  again the same and signed again, rather than paid nothing (migration
  0007), and a holder trades a renewal's tokens in before answering (for
  up to 20 seconds; later if the Worker is slow), so a payer can't spend
  them again elsewhere; a holder renews one request at a time, so two
  computers renewing at once aren't both charged.
- A shared file holds up to 127 MiB (it must fit, sealed, in the largest
  object a holder takes).
- A config file passed with `--config` counts as the default only when it
  is the default one, not because it's named `config.toml`: a test's
  `config.toml` elsewhere could otherwise reach the real account's data.
- Cleanup: the own-bucket leftovers (sealed storage settings, the
  `full-backends` build feature and the filesystem backend), the unused
  `Has` holder request, unused dependencies and dead code are gone.
- Earlier versions and deleted files stay for 30 days, then go, so an
  account's storage no longer grows with every edit. Once a day one of
  the account's computers lets older versions go (rustic's lock-free
  prune: unused data is marked first, and deleted a week later if nothing
  took it up again). The version each computer last synced is kept too,
  so one away for months picks up where it left off.

## 0.0.19 (2026-10-19)

- Holders are paid for what they served: a renewal keeps blobs on credit
  for up to three months and pays for the time already kept, never ahead;
  a holder asking more than it could have earned counts as failed. A
  holder that fails an audit or a renewal gets no new copies from that
  computer for 30 days. Placement favours steady, long-standing holders
  (the directory now says when each node was first seen).
- The account outlives the Worker: each computer keeps a sealed copy of
  its account's records and index, reads from it while omacloud.computer
  is out of reach, and puts it back when the Worker lost it (the daemon on
  its own, or `omacloud republish`). A sync that finds records older than
  it saw now says so. `server/backup.sh` copies the Worker's database off
  Cloudflare.

## 0.0.18 (2026-10-19)

- Erasure coding: objects of 1 MiB or more are kept as 4 data and 2
  parity shards on six holders on different networks, 1.5 times their
  size, and survive two holders going (two copies take twice their size
  and survive one). Small objects, and everything while the network has
  fewer than six independent nodes, stay as two copies. Audits run at
  once, and a holder that doesn't answer in 10 seconds is passed over.
- Share a file by link: `omacloud share <file>` prints a link that opens
  it for 7 days; `omacloud receive` downloads it on any computer with
  Omacloud, no account needed. The key is only in the link, after the `#`.
  `share --copy`, and Share a File in the app, put the link on the
  clipboard; `omacloud unshare` takes a link back before it expires.
  `share --days` (up to 365) keeps a link working longer, the daemon
  renewing the file from this computer's credits; `omacloud shares` lists
  what this computer shared.
- How much space you have: `omacloud node status`, `status --json`
  (`network.space`) and the app's Storage show what the account stores,
  its monthly cost in credits, the credits held and how many months they
  pay for, as of the daemon's last upkeep.
- Every file, online only: `omacloud mount` shows all the account's
  folders read-only in `~/Omacloud`, those skipped here too, each file
  fetched when it's opened (FUSE; `fuse3` is an optional dependency). The
  app's Overview opens it with Every File. It checks for a newer version
  every minute.
- Recently Deleted: `omacloud deleted` lists files deleted in the last 30
  days and not made again, with the version that brings each back; the
  app shows them under Overview, with Put Back.
- The Omacloud network is Omacloud's one storage: encrypted objects held
  by other Omarchy computers, with no accounts and no sign-in. `omacloud
  init` sets a computer up on it and shows the recovery code once;
  `omacloud join-code` prints a code another computer joins with (`init`
  with `OMACLOUD_JOIN_CODE`, then approval by fingerprint), and the
  recovery code alone still gets a computer in. `OMACLOUD_NETWORK` picks
  another network, and `dir:<path>` one kept in a directory, for
  development; `init --repo --coordinator` stays for development too.
- While the daemon runs, a computer gives space to the network: 20G unless
  `omacloud node give` says otherwise (`node status` shows it). It earns
  the tokens that pay for its own account's copies, which the daemon checks,
  renews and repairs every few hours. `omacloud node run` runs a node with
  no account.
- Each object is kept twice, on different networks, scrambled differently
  for each holder; the index of where they are and the coordination
  records are sealed, so the Worker at omacloud.computer can't read them.
  A key rotation moves everything to a new bucket with new keys.
- Leaving: `omacloud export --to <folder>` copies the repository to a
  folder plain restic reads; `omacloud gateway` serves it as S3 on this
  computer while it runs, and prints the restic command.
- omacloud.computer's network has a first seed and relay
  (relay1.omacloud.computer); computers reach holders through the relay
  only, so a holder never learns their address. One seed is a single
  point until more join (docs/design.md, "Not yet").
- Every storage alternative is gone, in favour of the network. A computer
  set up on its own bucket, Dropbox or Omacloud storage is told so
  (`status` gives `storage_gone`, other commands fail with it, exit 3, and
  the daemon stops rather than restarting); `omacloud init`, or setup in
  the app, keeps the old config and sync state aside as `.before-network`
  and sets it up again on the network. Files on the computer stay as they
  are, and sync up from there.
- Gone: your own S3 bucket (Hetzner, R2 and others) and its bucket keys
  (`omacloud bucket`, the desktop keyring, `--coordination-bucket`,
  `export --to-opt`); Dropbox; Omacloud storage with Google sign-in, its
  S3 gateway and the waitlist; the trusted contact's recovery card
  (`recovery contact`, `init --contact-card`). Shamir shares (`recovery
  split` and `combine`) stay.
- Gone with them: `OMACLOUD_SECRET_ACCESS_KEY`,
  `OMACLOUD_DROPBOX_CLIENT_SECRET`, `OMACLOUD_DROPBOX_AUTH_CODE`,
  `OMACLOUD_CONTACT_CARD`, `OMACLOUD_SERVICE_URL` and `OMACLOUD_KEYRING`.
  The package no longer depends on libsecret, which only the keyring used.
- Existing accounts don't carry over: create the account again on the
  network. Run `omacloud export` before upgrading: plain
  restic restores everything from what it prints.

## 0.0.17 (2026-10-16)

- Dropbox is one click: Connect Dropbox, allow Omacloud in the browser, and
  Dropbox sends the browser back to Omacloud. It uses Omacloud's own
  Dropbox app with PKCE, so there's no app to create and no key, secret or
  code to paste; changing the token after removing a computer works the
  same way. Without a desktop the command line prints the link and asks for
  the code. Your own Dropbox app (`--opt client_id=...`) still works.
- Setting up Dropbox no longer fails with "Creating directory `data/..`
  failed" or "HTTP 429": it skips making restic's 256 data folders, which
  Dropbox makes on upload anyway, and the coordination records wait and
  try again when Dropbox says it's being written to too fast.
- A new computer pulls from Dropbox about three times faster: up to 16
  requests at once instead of 4 (1,506 small files: 99 s instead of 302 s).
- The Omacloud app shows that setup is under way, from Create Account,
  Connect Dropbox, Sign In with Google or Join until it's done, instead of a
  brief "Setting up…" and then a long quiet wait.
- Joining with a join code says "asked to join the account" instead of
  leaving out what it asked to join.
- Setup no longer offers Backblaze B2: it's reported to refuse the
  create-only writes that keep computers in step, and it was never tested
  end to end. Other S3 storage (AWS, MinIO and others) is still there.

## 0.0.16 (2026-10-14)

- The `omacloud` command line follows the output contract the other
  Omarchy tools share (cloudmail, cloud-calendar, cloud-contacts,
  cloud-tasks, the iCloud tools): text on a terminal, and a JSON envelope
  `{"ok":true,"data":...,"summary":"..."}` when piped, from every command.
  `--json`, `--styled`, `--quiet` (only `data`), `--ids-only` and `--count`
  choose. A failure is `{"ok":false,"error":{"code","message","hint"}}` on
  stdout (text mode: `error:` and `hint:` on stderr), and the exit code says
  what kind: 2 invalid usage, 3 not set up or a key or code refused, 4 not
  found, 5 storage or network out of reach. `status --json` still works
  (`--json` is now global), and its data is in the envelope's `data`; a
  script reading text output passes `--styled`. `omacloud watch` keeps its
  exit codes, which the systemd unit relies on.
- What prints a secret prints it only to your terminal (stdin and stdout),
  and refuses as JSON or into a pipe: `init` creating an account or
  recovering with a card, `join-code`, `export`, and `recovery contact`,
  `split` and `combine`. `init` refuses before it makes anything here.
- Error messages no longer quote a damaged join code or a mistyped
  recovery share. The browser `init --hosted` and `recovery contact` open
  gets none of omacloud's secret environment variables.
- Commands ask (a secret, a confirmation) only on a terminal. `devices
  revoke` and `rotate` ask first, and need `--yes` where nobody can be
  asked; so does `restore` over an existing file.
- The Omacloud app shows what to do with each error (the command line's
  hint) beside the message, and runs the commands that show a secret on a
  terminal of its own, so a sign-in browser it opens can no longer hold the
  window up.

## 0.0.15 (2026-10-09)

- Once Omarchy's own `[omarchy]` package repository carries Omacloud, the
  installer installs it from there and adds no repository of its own, and
  removes the `[omacloud]` (or `[omacloud-aarch64]`) repository and Omarchy
  hook an earlier install added: pacman would never use them, since
  `[omarchy]` comes first. If you installed from Omacloud's repository, run
  the install command again once Omacloud is in Omarchy's repository to
  switch over. (#27)
- The recipe Omarchy's repository builds Omacloud from lives here, in
  `packaging/omarchy-pkgs/omacloud`, and CI checks it builds the same
  package as `pkgbuild/PKGBUILD`. After a release,
  `scripts/omarchy-pkgs.sh` carries the new version to it. The package now
  also installs `docs/design.md` beside the README.
- CI builds packages for commits after a release tag, which it refused
  until the next version bump. (#28)

## 0.0.14 (2026-10-09)

- Native aarch64 packages join x86_64 releases. The installer selects a
  separate signed ARM repository and removes the incompatible repository
  left by earlier installers on ARM computers.

- Dropbox is available as your own storage. Create an App folder scoped
  Dropbox app, authorize it from setup, and Omacloud keeps its encrypted
  repository and coordination records there. Other computers join by code;
  after removing one, a new authorization is shared with the remaining
  computers and the old token is revoked when they have switched.
- Deleting can be undone on Omacloud storage. Whatever your computers
  delete or replace there is kept for 14 days, encrypted like everything
  else and not counted in your quota, so if a removed computer or someone
  in your Google account wipes your files, ask at privacy@omacloud.computer:
  everything deleted or replaced since the time you give is put back
  (files added since stay).
- Up to your quota's worth of deleted files is kept: past that, deleting
  and replacing files on Omacloud storage is refused until some expires.
- An object on Omacloud storage can be at most 5 GiB (Omacloud's own are
  far smaller).
- Chromium follows you: bookmarks, search engines, browser settings and
  extensions sync between your computers with settings sync, and edits
  made on two computers merge: a bookmark added on each, or one moved here
  and renamed there, both land. The same thing changed on both (one
  bookmark renamed twice) keeps one computer's version, and `omacloud
  settings` and the app say which, on every computer, for a week. Changes from another computer are written into
  Chromium once it's closed, never while it runs; `omacloud settings` and
  the app say when some wait. An extension added on one computer installs
  on the others at Chromium's next start, without root; for a profile
  other than the first, the app offers it to install. History, passwords,
  cookies, open tabs and extensions' own data stay on each computer, as do
  the home page, startup pages and default search engine, which Chromium
  guards against change.
- Saved Wi-Fi networks sync too, keys and all, through NetworkManager and
  without root. A network forgotten on one computer is forgotten on the
  others that had it. One saved on two computers with different keys keeps
  each computer's own key until it's changed on one of them, and a network's old settings are backed up
  before a change from another computer replaces them. A network you're
  connected to isn't forgotten under you: it goes once you disconnect. A
  change NetworkManager turns down is shown as not applied, not tried
  again every sync. A write into Chromium or NetworkManager that fails
  for another reason is tried again, less often each time, and `omacloud
  settings` says why. Enterprise (802.1X) and WEP networks stay on each
  computer, and with iwd instead of NetworkManager, Wi-Fi doesn't sync
  (iwd keeps its networks where only root can read them); `omacloud
  settings` says which.
- More of your setup follows you: `.bash_aliases`, `.inputrc`, git's
  settings, fish's `config.fish` and functions, Neovim's `init.lua` and
  `lua/`, and the settings of mise, lazygit, mpv and fastfetch. Shell
  histories stay on each computer, and so do `.bash_profile`, `.profile`
  and fish's `conf.d`, where installers add lines that only work where
  they ran.
  `.npmrc`, which can hold a token, goes in the keys you seal with
  `omacloud secrets save`, as does git's `credentials` file.
- Your AI agents' setup follows you too: the settings, instructions,
  skills, hooks and themes of Claude Code, Codex, Gemini, opencode, Cursor,
  pi, Grok and Copilot, and herdr's config. Their sign-ins, sessions,
  history, caches and databases stay on each computer, and Omacloud
  refuses any credential, auth or token file by name whatever else says
  to sync it. Below a skills or hooks folder only text files up to 2 MiB
  sync, never `node_modules`, `.git` or caches, and a file or folder you
  link in from elsewhere is left alone (and listed), rather than stopping
  settings sync. API keys written into these settings files sync with
  them, end-to-end encrypted, readable by every computer of yours.
  Codex's trusted projects and pi's version note stay on each computer;
  two computers' first Codex configs combine, servers and all.
- `omacloud settings`, `omacloud status` and the app's Omarchy page list
  what syncs (shell and dotfiles, AI agents, desktop and apps, Chromium
  by profile, Wi-Fi) and how each stands: in sync, waiting for Chromium to close,
  extensions to install, edits settled lately, a change to choose, or not
  available and why.

## 0.0.13 (2026-10-07)

Nothing you save is lost to a sync in progress.

- A file you save while Omacloud is bringing in changes from another
  computer is no longer overwritten or deleted: your version stays (as a
  conflict copy, beside the other computer's) and syncs everywhere. A
  setting stays as you saved it, and the other version waits for
  `omacloud settings resolve`.
- A file that's already here, the same as another computer's (copied over
  before its folder synced), is left as it is rather than kept as a
  conflict copy: it only takes the other computer's time.
- Changes the file watcher missed are found: when the system drops events,
  and every ten minutes, Omacloud looks over all your synced files. A synced
  folder deleted and made again is watched again.
- After an upgrade, the running Omacloud restarts into the new version on
  its own, instead of at your next login.
- A merged or resolved setting is saved the way an editor saves it, so a
  crash midway can't leave it cut short.
- Settings backups and held versions are readable by you alone, and only the
  newest 100 backups are kept.
- A stray entry in the account's storage is reported as an error instead of
  stopping Omacloud, and checking a file that's already in place no longer
  reads it into memory whole.
- Omacloud storage has a waitlist. Signing in without an invitation puts
  you on it and says so; on omacloud.computer you can ask with just your
  email, confirmed by a link emailed to you. An invitation now comes by
  email, with how to start.
- Too many sign-ins in a minute are turned away with a message saying to
  wait, instead of a bare failure.
- Uploads side by side can no longer take an account past its quota, and
  uploads left unfinished for a day are cleared away.
- An account holds at most 20 storage keys: signing in past that retires
  the oldest, and a computer still using it signs in again.

## 0.0.12 (2026-10-06)

- The Recovery page's button reads Create Recovery Card (it was Make a
  Card), and the card is called a recovery card throughout the app.

## 0.0.11 (2026-10-05)

A trusted contact can help you back into your account.

- A trusted contact: someone you trust, like your partner, keeps a printed
  card that gets you back into your account if you lose your recovery code
  and every computer. The card works only with your Google sign-in, so on
  its own it opens nothing. Recovery in the app makes, prints and removes
  it; on a new computer, enter the card beside Sign In with Google. Needs
  Omacloud storage. From the terminal: `omacloud recovery contact` and
  `omacloud init --hosted --contact-card`.
- Setup's Sign In with Google takes a recovery code too, for when no
  computer is left to approve a new one.
- The app's Recovery page no longer splits the recovery code into shares;
  `omacloud recovery split` and `combine` still do.
- A computer that joined after a storage key change (approved, or with the
  recovery code) can sync: it no longer stops with "the new bucket key
  wasn't sealed to this computer".

## 0.0.10 (2026-10-05)

A lost computer is cut off from Omacloud storage too.

- Removing a computer from an Omacloud storage account switches the others
  to a new storage key, which Omacloud makes, and once all have switched
  the old keys are retired: the removed computer can't reach your storage.
  No key to make or paste. `omacloud bucket set-key` does the same from the
  terminal.
- A computer whose storage key was retired while it was away signs in with
  Google again: `omacloud bucket set-key --here-only`.

## 0.0.9 (2026-10-05)

Omacloud storage: sign in with Google and there's nothing else to set up.

- Setup's first choice is Sign In with Google. Your files are kept on
  Omacloud storage (omacloud.computer, in the EU), still encrypted on your
  computer before they leave it; Omacloud can't read them. It's by
  invitation for now. Your own bucket remains the other choice, as before.
- Signing in on another computer of yours asks to join; approve it by its
  fingerprint, as with a join code. `omacloud init --hosted` does the same
  from the terminal.
- An idle computer checks for changes with one small request instead of a
  full sync: about a tenth of the requests, which saves battery and, with
  providers that charge per request, money. A full sync still runs every
  ten minutes.
- New repositories keep pack files under 64 MiB, so no upload exceeds what
  storage behind Cloudflare accepts.

## 0.0.8 (2026-10-03)

OneCloud is now Omacloud: the app, the `omacloud` and `omacloud-app`
commands, `~/.config/omacloud`, `.omacloudignore`, the `[omacloud]` package
repository and github.com/ferdousbhai/omacloud.

- A clean break: stored formats changed with the name, so an account made
  with OneCloud doesn't open here. Set up again; your files are still on
  your computer. install.sh removes the old package and repository.
- The daemon fix from 0.0.7 (connections the provider closes) carries over.

## 0.0.7 (2026-10-03)

- Fix: background sync was killed a few minutes in when the provider closed
  an idle connection (Hetzner does after a minute or two): the next request
  raised SIGPIPE, which Omacloud had set to end the process. It's ignored
  again, so a closed connection is an error the daemon retries; output piped
  into `head` still ends quietly.
- The daemon's log no longer repeats the storage library's progress lines
  every few seconds.

## 0.0.6 (2026-10-02)

Setting up with Hetzner is one page.

- Get a Key opens the Hetzner Console; generate credentials there and paste
  both keys. Omacloud makes a private bucket for itself (`omacloud-` and a
  random name), so there's no bucket to create, name or configure. "Use a
  bucket I already have" is still there.
- `omacloud init --repo opendal:s3` without `--opt bucket=` makes the
  bucket, for any S3 storage whose key can.
- Plain errors when the provider refuses the key, or the key can't create
  buckets.
- With R2 and B2 you still make a bucket and a key just for it: a key that
  could create buckets there would reach every bucket in the account.

## 0.0.5 (2026-10-02)

Choosing what syncs, as on iCloud.

- Setup asks what to sync, with switches and sizes: Documents, Pictures,
  Music, Videos, Downloads and Omarchy settings. Documents, Pictures and
  Omarchy settings start on. Desktop is offered only where it's a folder of
  its own (Omarchy points it at your home).
- Overview has the same switches any time, with Open buttons and sizes, and
  Add Folder for any other folder in your home. Switching a folder off asks
  first, then keeps its files on this computer.
- Anything named like `name.nosync` stays on its computer, as on iCloud.
- `omacloud init --folders Documents,Pictures --settings` for the same from
  the terminal.
- Setup's Hetzner steps no longer read "private" as a bucket name.

## 0.0.4 (2026-10-01)

- Reproducible builds: two builds of the same tag give byte-identical
  binaries wherever they run, and the binaries no longer carry the
  builder's home directory. CONTRIBUTING.md says how to check a release.
- docs/providers.md: setting up Hetzner, Cloudflare R2, Backblaze B2 or
  other S3 storage, and what was tested on each.

## 0.0.3 (2026-10-01)

Omacloud is your own bucket only: the code for running it through a server
of ours is gone, and with it the commands that needed one. Nothing changes
for an existing setup.

- `omacloud share` is gone until folders can be shared through your own
  bucket (#8).
- Computers learn of changes by checking the bucket, as before.

## 0.0.2 (2026-10-01)

Easier to set up.

- Setup asks which storage provider you use (Hetzner, Cloudflare R2,
  Backblaze B2 or other S3 storage) and shows the two steps to get a bucket
  and a key there, with a link; the endpoint and region follow from your
  answers. A bucket with object lock gets its second bucket from a switch.
- The recovery code is confirmed by typing its last four characters.
- Background sync starts as soon as a computer is set up, not at the next
  login.
- Devices has Show Join Code, so adding a computer needs no terminal.
- Opening Omacloud while it's open brings its window forward instead of a
  second one.
- Plain wording about cost: you pay your storage provider; Omacloud charges
  nothing.

## 0.0.1 (2026-10-01)

The first release. Everything lives in your own S3 bucket (Hetzner, R2, B2,
MinIO), and nobody sits in between.

- Syncs Desktop, Documents and Pictures in place on every computer, as iCloud
  does; `omacloud folders add|skip` for others. Folders match by what they
  are, so a German computer's `Dokumente` is another's `Documents`.
- Omarchy settings from the dots manifest's shared tier, with three way
  merges and backups; package lists per computer; ssh and gpg keys sealed so
  only the recovery code opens them.
- End to end encrypted, in plain restic format: `omacloud export` gives what
  plain restic needs to restore without omacloud.
- Devices in a signed chain: join with a join code and approval, or the
  recovery code; remove a device and change the key.
- Cut off a lost computer: `omacloud bucket set-key` hands every other
  computer a new bucket key, sealed so a removed one gets nothing;
  `omacloud bucket status` says when the old key can go. A computer that
  was away until the old key was gone is told how to catch up
  (`omacloud bucket set-key --here-only`).
- The bucket key lives in the desktop keyring, not in a config file.
  Secrets never go on a command line: the secret key, recovery code and
  join code come from the environment or a prompt that doesn't echo.
- Versions of every file, restore to any of them.
- Social recovery: split the recovery code among people you trust.
- The Omacloud app (`omacloud-app`, GTK): set up a computer, see when it
  last synced, folders, devices (removing one walks through the bucket key
  change), Omarchy settings, ssh and gpg keys, recovery. Fits narrow
  windows. Desktop notifications from the daemon.
- A new computer gets small files and documents first, pictures last, and an
  interrupted first sync resumes.
- Bandwidth cap, pause on battery, delete protection on the bucket respected.

Not yet: sharing with other people, online-only files.
