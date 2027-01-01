# Omacloud: Encrypted iCloud for Omarchy

**[omacloud.computer](https://omacloud.computer/)** · Encrypted iCloud Drive, Time Machine, and Mac Migration Assistant alternative for [Omarchy](https://omarchy.org) and Arch Linux (`x86_64` and `aarch64`): sync and back up home folders, dotfiles, Omarchy settings, AI agent skills, Chromium bookmarks and extensions, Wi-Fi, package lists, and SSH/GPG keys across one computer or many, with 30-day version history and Recently Deleted. Use [Storage at Omacloud](#storage-at-omacloud) (1 GB free, or paid plans with 24/7 remote MCP access to your files) or sync free forever on your own Google Drive, Dropbox, S3 bucket, or local drive, with a native GTK4 desktop app, bar widget, zero-knowledge browser reader, CLI, and MCP server.

> Looking for native Linux clients for Apple's own iCloud servers (Apple Notes, Photos, Mail, Calendar, Reminders, Find My, and Apple iCloud Drive)? Use [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy) ([ferdousbhai.com/icloud](https://ferdousbhai.com/icloud)).

![Omacloud overview: sync status and home folder switches](docs/overview.png)

## Install

On Omarchy (x86_64 or aarch64):

```sh
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/omacloud/releases/download/v0.0.58/install.sh &&
  echo "89b8597b56133cf6a2098654ece41de542f09743d853c18e3d7def6acb1a84a0  $f" | sha256sum -c && bash "$f"'
```

Root downloads the installer into its own temp file, verifies its SHA-256, and executes that same file. Pass `--with-skill` (or run `omacloud skill install` later) to register the coding-agent skill. Then open Omacloud (`Super+Space`, type Omacloud) or use the CLI.

- **Package source:** installs from `[omarchy]` when available (same as `omarchy pkg add omacloud` or Install > Service > Omacloud). Otherwise adds Omacloud's signed repo (`[omacloud]` on x86_64, `[omacloud-aarch64]` on aarch64; GPG fingerprint `5213 0299 581D AD68 5226 900C A89C A1A6 A1E7 4251`). Re-running the installer migrates to `[omarchy]` if it later carries Omacloud, and `omarchy update` keeps it current.
- **Build from source:** `git clone https://github.com/ferdousbhai/omacloud.git && cd omacloud/pkgbuild && makepkg -si` (requires Rust/Cargo and `base-devel`).

## Setup

Run `omacloud init` (or open the app) on the first computer and pick storage:

```sh
omacloud init --provider omacloud                                           # 1 GB free; --plan 100gb|500gb
omacloud init --provider gdrive                                             # Google Drive / Google One
omacloud init --provider dropbox                                            # Dropbox
omacloud init --provider r2 --account <id> --bucket <name> --access-key-id <id>
omacloud init --provider hetzner --location fsn1 --bucket <name> --access-key-id <id>
omacloud init --provider s3 --endpoint <url> --bucket <name> --access-key-id <id>
omacloud init --provider folder --path /run/media/$USER/Backup              # ext4, btrfs, or NFS (needs hard links)
omacloud init --repo <path> --coordinator <dir>                             # local directories (development)
```

See [docs/providers.md](docs/providers.md) for bucket setup, CORS, delete protection, and [folder/NAS limits](docs/providers.md#a-folder-a-drive-or-a-nas). `init` verifies storage capabilities and prints your **recovery code** once: write it down offline (keep a copy with someone you trust). Losing both the recovery code and all devices locks you out permanently.

To add another computer, run `omacloud devices join-code` on an approved device (or Devices in the app), pass the code privately, then on the new computer:

```sh
read -rs OMACLOUD_JOIN_CODE && export OMACLOUD_JOIN_CODE
omacloud init                          # prints this computer's fingerprint
omacloud devices approve <fingerprint> # on an existing computer after comparing fingerprints
```

With no existing computer at hand, pass `--provider ...` and set `OMACLOUD_RECOVERY_CODE` to join without approval. Secrets never go on the command line: pass `OMACLOUD_RECOVERY_CODE`, `OMACLOUD_JOIN_CODE`, or `OMACLOUD_SECRET_ACCESS_KEY` via env or no-echo prompt.

Give family and friends their own account (their own Drive/Dropbox, or their own bucket and bucket-scoped key; on Hetzner, a separate project per person since keys span a project). Never share one account: every device on an account reads all its files and Wi-Fi keys.

## Storage at Omacloud

1 GB free (no card, ideal for Omarchy settings, AI agents, keys and small folders, plus 20 free hosted remote MCP preview calls on any account). Paid plans start with a **14-day free trial** and include both dedicated encrypted Cloudflare R2 storage (with browser uploads, 5-minute phone links, and zero CORS/IAM setup) and unlimited **24/7 hosted remote MCP (`https://omacloud.computer/mcp`, chat with your files from Claude, Gemini, or Codex even when your PC is off)**: **100 GB for $3.99/mo ($39/yr)** or **500 GB for $9.99/mo ($99/yr)** via Stripe. Computers talk to R2 directly with client-side encryption. Unlimited sync on your own Google Drive (Google One), Dropbox, S3-compatible bucket (Cloudflare R2, Hetzner, AWS S3, MinIO, SeaweedFS), or local drive/NAS is free forever (plus free self-hosted local `omacloud mcp`), with no account with us, no analytics, and plain `restic` or `rustic` export via `omacloud export`.

- `omacloud plan 100gb|500gb [--yearly]` opens Stripe checkout (14-day free trial on first subscription; prorated on upgrade); `omacloud plan` shows status; `omacloud plan manage` opens billing/cancellation. Works on your own Drive/Dropbox/S3 too if you want hosted 24/7 remote MCP without moving storage.
- When full (or when a change exceeds remaining space), local uploads wait while remote pulls continue. Free storage is checked daily: accounts holding over 3x their 1 GB quota lose their key until upgraded. Limit: 3 free accounts/day per network.
- Recovery on a new machine needs only the recovery code: `OMACLOUD_RECOVERY_CODE=... omacloud init --provider omacloud`.
- **Cancellation:** accounts at or under 1 GB stay free. **Accounts over 1 GB are deleted with all history** (local files stay). Copy out first with `omacloud export --to <folder>`.

## What syncs

Each computer chooses per folder, settings group, or settings file (`omacloud choose`): `sync` (shared), `backup` (versioned per-device copy only, never applied to other devices), or `off`.

```sh
omacloud choose                         # show what every computer syncs
omacloud choose Music sync              # or ~/Music
omacloud choose Pictures off            # stops syncing here; keeps local and cloud files
omacloud choose Documents/Notes off     # subfolder exclusion
omacloud choose ~/.gitconfig backup     # backed up only from this computer
```

- **Folders:** Desktop, Documents, Pictures, Music, Videos, Downloads, plus any home folder (matched across locales by XDG role). On your own storage, Desktop/Documents/Pictures start on; on the free 1 GB tier, settings start on and folders start off. New home folders trigger a notification to sync. `omacloud choose <name> remove --yes` drops a folder from the cloud without deleting local files.
- **Exclusions and iCloud:** `name.nosync` stays local. A folder containing `.nosync` (such as iCloud for Omarchy's `Documents/Notes`, `Documents/Reminders`, `iCloud Drive`) stays off by default; opt in per computer with `omacloud choose "iCloud Drive" sync` (leave off on machines still using iCloud; `.nosync` and `.icloud-notes/` never sync). With iCloud for Omarchy installed, the app menu offers **Move from iCloud…** (`icloud leave`).
- **Omarchy settings, shell, web apps, theme:** shared files from Omarchy's dots manifest, shell dotfiles (`.bash_aliases`, `.inputrc`, git, fish config/functions, Neovim, mise, lazygit, mpv, fastfetch, herdr, night light, About/screensaver; never `.bash_profile`, `.profile`, or fish `conf.d`), Omarchy web apps and icons, and the active Omarchy theme. Machine-local files (`monitors.lua`, `hyprland.lua`, `autostart.lua`, `input.lua`, `shell.json`, Claude Code's `settings.local.json`) are `backup` or `off`, never `sync`.
- **AI agents:** settings, skills (`~/.agents/skills` and per-agent), commands, themes, and Claude Code project memory across Claude Code, Codex, Gemini, Antigravity, opencode, pi, Grok, and Copilot. Global instruction files (`~/.claude/CLAUDE.md`, `~/.agents/AGENTS.md`, `AGENTS.md`, `GEMINI.md`) default to `backup`; opt into `sync` per computer. Auth/credential/token files are refused by name; inline API keys in settings sync encrypted. Skills sync text files <= 2 MiB only (no `node_modules`, `.git`, caches). Managed files/skills (`.managed-by-*`), symlinks, machine-local hooks (portable hooks naming no file or using `~`/`$HOME` sync), Codex trusted projects, and pi device IDs stay local.
- **Chromium:** bookmarks, search engines, allowlisted preferences, and Web Store extensions per profile (matched by name). Applied when Chromium is closed. History, passwords, cookies, open tabs, extension data, and MAC-guarded preferences (home/startup/default search) stay local.
- **Wi-Fi:** NetworkManager saved networks and keys (no root; skips 802.1X, WEP, and iwd). Differing keys per device stay separate until updated on one.
- **Packages and SSH/GPG keys:** per-computer package lists (`omacloud restore --packages --from <name>`); `~/.ssh`, `~/.gnupg`, and token files sealed exclusively to the recovery code (`omacloud secrets save` / `restore`).

`omacloud status --scope settings` shows sync status, pending Chromium writes, extension installs, and conflicts (`omacloud conflicts` lists and resolves both file and settings conflicts). First join takes the union of files (preserving older differing copies as `name.sync-conflict-<date>-<time>-<device>.ext`); settings that differ wait for a choice unless one is a strict line-addition superset. Subsequent deletes propagate and remain in Recently Deleted for 30 days.

**Catch up a new computer:**

```sh
omacloud restore --machine --from laptop --yes             # settings, files, packages, daemon; add --replacing for laptop's backed-up-only files (kept 30 days after removal)
omacloud secrets restore --from laptop --yes               # SSH/GPG keys (prompts for recovery code)
```

## Versions, browser access, remote AI (MCP), and leaving

- **Versions:** kept 30 days (every version for 24h, hourly for 7d, daily to 30d). `omacloud versions <path>`, `omacloud restore <path> --at <n> [--to <dest>]`, and `omacloud versions --deleted` (or Recently Deleted in Overview).
- **Browser ([omacloud.computer](https://omacloud.computer/)):** static WASM reader decrypting directly in the tab (Files, Photos, Recents). Nothing stays signed in; closing the tab or pressing Lock clears keys. Open on a phone via `omacloud web link` (or Open on a Phone in the app): 5-minute QR/link carrying keys in the URL `#` fragment (never sent to the server), supporting uploads up to 100 MB (a running computer ingests them within ~1 min). `omacloud web code` prints a persistent read-only code. Buckets need a CORS rule ([docs/providers.md](docs/providers.md#reading-in-a-browser)); Dropbox needs nothing; Google Drive supports `web code` read-only (no web links or uploads).
- **Chat with your files from your phone (Gemini, Claude, Codex, ChatGPT):** two ways, both OAuth 2.1 + PKCE + DCR + CIMD:
  - **Hosted remote MCP (`https://omacloud.computer/mcp`, 20 free preview calls on any account, then unlimited with 100 GB & 500 GB plans + 14-day free trial; works even when your computers are offline):** add `https://omacloud.computer/mcp` in Claude (`claude.ai` -> Settings -> Connectors -> Add custom connector, or `claude mcp add --transport http --scope user omacloud https://omacloud.computer/mcp`), Gemini (`gemini.google.com` -> Settings -> Connected Apps -> Add a custom app, or `gemini mcp add --transport http omacloud https://omacloud.computer/mcp`), or Codex (`codex mcp add omacloud --url https://omacloud.computer/mcp`, or ChatGPT Connectors). When your browser opens Omacloud, run the shown `omacloud mcp approve <CODE>` command (or open the Omacloud app -> **Connect AI…** and enter the 8-character code) and your AI app connects automatically (read + encrypted inbox writes on R2, Dropbox, or S3, synced when a computer wakes). Away from your computer, paste `omacloud mcp code` (or your 28-character recovery code for read-only access on Storage at Omacloud). Vault keys are split-key sealed inside your AI app's OAuth token and never stored at rest in D1; revoke anytime for free at [omacloud.computer/mcp/manage](https://omacloud.computer/mcp/manage).
  - **Local self-tunnelled MCP (`omacloud mcp`, free & MIT; zero server decryption even in memory + local Recall OCR search):**
    ```sh
    omacloud mcp init --enable                  # or --pair-only (10-min codes only) or --read-only
    tailscale funnel --bg 7432                  # or --https=8443 7432 if port 443 is busy
    # or: cloudflared tunnel --url http://127.0.0.1:7432
    omacloud mcp pair                           # mint a 10-minute one-time approval code
    ```
    Access in both modes is sandboxed strictly to your synced folders (hidden files, symlinks, `.omacloud`, excluded subfolders, and SSH/GPG secrets are always blocked). Manage local clients with `omacloud mcp status` and `omacloud mcp revoke <id|--all>`.
- **Leaving:** `omacloud export` prints the plain `restic`/`rustic` restore command with password and credentials (rclone for Drive/Dropbox); `omacloud export --to <folder>` copies the repository locally first.

## Lost computer

Run `omacloud devices revoke <fingerprint> --lost` (or Devices > It's Lost or Stolen) to revoke the device and rotate the repository to a new encryption epoch.

- **Dropbox:** re-authorize when prompted; the old token is auto-revoked once all remaining computers switch.
- **Google Drive:** Google revokes the old grant immediately; re-authorize, then run `omacloud bucket set-key --here-only` on remaining computers.
- **S3 buckets:** create a new key at your provider, run `omacloud bucket set-key --access-key-id <id>`, wait until `omacloud bucket status` shows all peers switched, then delete the old key at the provider. Enable [delete protection](docs/providers.md#delete-protection) so a lost key cannot wipe history before rotation.

## Keyboard

Navigate with Tab/Enter/Space; Escape closes dialogs or steps back in setup. Shortcuts pause while a dialog is open (`?` also pauses while typing).

| Key | Does |
|---|---|
| `?` | Shows every shortcut (not while you type in a field) |
| `F1` | Shows every shortcut |
| `Ctrl+Q` | Quits (a running command finishes first) |
| `Ctrl+W` | Closes the window |
| `Ctrl+1` | Overview |
| `Ctrl+2` | Devices |
| `Ctrl+3` | Omarchy (settings sync) |
| `Ctrl+4` | Keys |
| `Ctrl+R` | Syncs now |
| `Ctrl+D` | Overview: shows Recently Deleted |
| `Ctrl+P` | Overview: opens your files on a phone |
| `Ctrl+B` | Overview: starts background sync when stopped |
| `Ctrl+J` | Devices: shows a join code |
| `Ctrl+S` | Keys: saves this device's secrets (asks first) |
| `Ctrl+Enter` | Setup: continues (same as the highlighted button) |

## Agent skill and scripting

[plugin/skills/omacloud/SKILL.md](plugin/skills/omacloud/SKILL.md) is embedded in the CLI and opt-in; installing it copies it to `~/.agents/skills/omacloud` and links it into `~/.claude/skills` (refreshed on upgrades only when explicitly installed via `omacloud skill install`, marked `.opted-in-by-omacloud`):

```sh
omacloud skill install
omacloud skill remove
```

Install before `omacloud` is present: `/plugin install omacloud --marketplace ferdousbhai/omacloud` (Claude Code) or `codex plugin marketplace add ferdousbhai/omacloud && codex plugin add omacloud@omacloud` (Codex).

Terminal output is styled text; piped or `--json` output is `{"ok":true,"data":...,"summary":"..."}` on stdout (exit 0). Failures exit 1 to stderr as `{"ok":false,"error":{"code":"...","kind":"...","message":"...","hint":"..."}}` (one line when piped/`--json`). Flags: `--ids-only > --count > --quiet > --json > --styled`.

| `kind` | Meaning |
|---|---|
| `usage` | Invalid request, unsupported bucket, missing `--yes` off-TTY, `terminal_required`, ambiguous fingerprint, already set up |
| `setup` | Not set up, not approved, settings sync off, refused key or code |
| `not_found` | Missing device, version, package list, or secrets bundle |
| `unavailable` | Storage, network, or systemd unreachable |
| `error` | Anything else |

Interactive prompts and confirmations require a TTY on stdin and stdout; otherwise pass `OMACLOUD_*` env vars and `--yes`. Secret-printing commands (`init` for a new account, `devices join-code`, `web code`, `web link`, `export`, `mcp approve`, `mcp code`, `mcp init` without `--pair-only`, `mcp pair`, `mcp token`) refuse off-TTY with `terminal_required` (guard against accidental capture, not a boundary against full-PTY wrappers; see [docs/design.md](docs/design.md)).

`omacloud watch` exit codes (used by systemd): `2` removed/unverifiable/retired storage (no restart), `75` upgrade/settings/key reload (restart), `1` other error.

## Configuration, bar widget, and Recall

```toml
# ~/.config/omacloud/config.toml (0600; holds storage credentials)
notifications = true          # false disables desktop notifications
# keep_days = 30              # version history window in days (0 keeps latest only)

[limits]
# bandwidth = "5MiB"          # average cap/sec (1s burst after idle)
# connections = 4             # parallel storage requests
pause_on_battery_below = 20   # discharging %; 0 disables

[repo]
repository = "opendal:s3"
```

The daemon runs at nice 10 with idle I/O priority. Ignore rules use gitignore syntax from built-in defaults, `~/.config/omacloud/ignore`, and `~/.omacloudignore`.

The package installs the bar widget automatically (`omacloud bar on` / `off`). It is also available standalone as Omarchy plugin `ferdousbhai.omacloud` (`manifest.json`):

```sh
omarchy plugin add https://github.com/ferdousbhai/omacloud --enable
omarchy plugin remove ferdousbhai.omacloud
```

Reads only the daemon's runtime status line and calls `omacloud open` (or opens `#install` if `omacloud` is missing).

If [Recall](https://ferdousbhai.com/recall) is installed, **Open Recall** appears in Overview. Recall's model weights and partial downloads are excluded from sync.

## Docs

- [AGENTS.md](AGENTS.md#layout): codebase index, conventions, gotchas
- [CONTRIBUTING.md](CONTRIBUTING.md): local checks, QA, packaging, releases
- [docs/design.md](docs/design.md): architecture, coordination, threat model
- [docs/format.md](docs/format.md): byte-level storage and cryptography spec
- [docs/providers.md](docs/providers.md): provider setup, delete protection, CORS
- [server/README.md](server/README.md) and [web/README.md](web/README.md): Worker and browser reader

## More Linux & Omarchy apps

All native Linux and Omarchy apps live at [ferdousbhai.com](https://ferdousbhai.com):

- [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy): native Linux apps and CLIs for iCloud Mail, Calendar, Contacts, Notes, Reminders, Photos, Find My, and iCloud Drive.
- [Messages](https://github.com/ferdousbhai/messages-for-omarchy): WhatsApp, Telegram, and Signal in one GTK4 app with a Screener, local plaintext folders, and CLIs.
- [Recall](https://github.com/ferdousbhai/recall-for-omarchy): offline Spotlight and semantic search for photos, screenshots, PDFs, audio, video, and code.
- [Cloudmail](https://github.com/ferdousbhai/cloudmail): private custom-domain email with a Screener, native desktop app, web PWA, and CLI on Cloudflare.
- [Ghost](https://ferdousbhai.com/ghost) ([GitHub](https://github.com/ferdousbhai/ghost)): local-first personal AI assistant for Omarchy, Linux, and Apple Silicon macOS over your mail, chats, calendar, notes, photos, and files, running on local models or your existing AI subscriptions.
- [For you](https://ferdousbhai.com/for-you) ([GitHub](https://github.com/ferdousbhai/for-you)): local AI chief of staff for Omarchy, Linux, and Apple Silicon macOS across mail, chats, calendar, and GitHub; mutes the noise, queues 1-click actions with undo, and wakes your coding agents when real events hit.
