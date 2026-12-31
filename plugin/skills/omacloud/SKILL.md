---
name: omacloud
description: Use Omacloud through Bash for encrypted file/settings sync, device status, file versions and restores, and machine migration; install or set it up when requested. Use for Omacloud tasks, not general cloud documents or calendars.
---

# Omacloud

E2E-encrypted restic sync for files, Omarchy settings, agent configs, packages, and SSH/GPG keys. [Docs](https://github.com/ferdousbhai/omacloud).

## Quick Reference

Global flags: `--quiet` (bare `data`), `--json` (envelope; piped default), `--styled` (text), `--ids-only`, `--count`. Lists cap at 20 (`choose`: 30); `--limit 0` = all.

| Task | Command |
|---|---|
| Status / sync | `omacloud status [--scope overview\|devices\|settings\|secrets]` · `sync` · `sync pause\|resume` |
| Folders / scope | `omacloud folders list [--limit N]` · `folders remove '<name>' --yes` · `choose [--limit N]` · `choose '<what>' sync\|backup\|off` (a folder, subfolder, `settings`, a settings group, or a settings file) |
| Devices | `omacloud devices list [--limit N]` · `devices approve <fp>` · `devices revoke <fp> [--rotate] [--lost] --yes` |
| Settings / conflicts | `omacloud settings status` · `settings resolve '<path>' --keep local\|remote\|each --yes` · `conflicts list` · `conflicts resolve '<path>' --keep mine\|theirs\|both --yes` |
| History / restore | `omacloud deleted [--days 30] [--limit N]` · `versions '<path>' [--limit N]` · `restore '<path>' --at <N> --to '/tmp/<file>.vN'` (`--yes` overwrites) |
| Prefs / compact | `omacloud prefs [--bandwidth R\|none] [--battery N] [--notifications on\|off] [--keep-days N]` · `compact [--keep-days 0] --yes` |
| Packages / secrets / migrate | `omacloud packages list` · `packages restore --from <dev> [--yes]` · `secrets list\|save\|restore --from <dev> [--yes]` · `restore-machine --from <dev> [--replacing] --yes` |
| Keys / sign out / MCP / plan | `omacloud bucket status\|set-key [--access-key-id <id>] [--here-only]` · `sign-out --yes` · `mcp status\|revoke <id\|--all>\|init --pair-only --enable` · `bar on\|off` · `subscription [manage]` · `subscription plan 100gb\|500gb [--yearly] [--yes]` |

## Safety Rules

- **No secrets:** `init` (new account), `join-code`, `web code`, `web link`, `export`, `mcp approve`, `mcp code`, `mcp init` (without `--pair-only`), `mcp pair`, `mcp token` fail off-TTY with `terminal_required`. Have the owner run them in their terminal; never bypass (no PTY/`script`), never run even on a TTY, never put codes/keys/passwords in chat or CLI args (CLI uses no-echo prompts or `OMACLOUD_*` env vars). `OMACLOUD_JOIN_CODE`/`OMACLOUD_RECOVERY_CODE` joins and `web link --close` print no secret.
- **Confirm mutations:** sync is bidirectional, so never start `watch` or `systemctl --user start omacloud` to inspect. Confirm with owner before `--yes` (`restore` overwrite, `devices revoke`, `folders remove`, `packages restore`, `restore-machine`, `compact`, `settings resolve`, `conflicts resolve`, `sign-out`), paid plans (warn: >1 GB hosted accounts are deleted on cancel), or scope changes. Always restore to `/tmp/<file>.vN` and show copy before overwriting a live file. Inspect `status --scope settings` before `settings resolve` (never blindly pick `remote`; local files may hold API keys).
- **Inputs & scope:** quote filenames (`status.noisy`) as data; verify device fingerprints out of band; never run `server/` deploy/release scripts; follow `omarchy` skill for direct Omarchy edits; isolate tests with `OMACLOUD_CONFIG` (never `~/.config/omacloud`).

## Output & Diagnostics

Piped stdout: `{"ok":true,"data":...,"summary":"..."}` (exit 0). Error: exit 1, empty stdout, 1-line stderr `{"ok":false,"error":{"code","kind","message","hint"?}}`; follow its `Try:` hint. Report errors and `offline: true` explicitly.

- **Stuck sync:** check `status` in order: `set_up: false` -> `daemon: false` (`systemctl --user status omacloud`) -> `offline: true` -> `daemon_says.text` (battery <20%, full, awaiting approval, refused key) -> `synced_at` -> `requests` -> `settings.held` / `file_conflicts`; then run `omacloud sync` (`not_approved` -> `devices approve`) and `journalctl --user -u omacloud -n 50`.
- **Noisy (`status.noisy`):** >10 pushes/hr throttles to 1/30m (clears after 1 quiet hr). Check `lsof`; ask owner before `choose '<path>' off`.
- **Exclusions & Git:** live `.git/` directories stay per-computer automatically while `.git-bundles/<device>.bundle` replicates commit history E2EE across devices and `restore-machine`; keep scratch/re-rendered large binaries (`*.blend1`, raw video/renders) out via `name.nosync` (stays local), `choose '<path>' off`, or `~/.omacloudignore`.

## Install (only if missing & requested)

Check `command -v omacloud`. Uses `[omarchy]` when available else adds Omacloud's signed repo; if `sudo` prompts, have owner run it (install != setup). Never pipe downloads into a shell:

```bash
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/omacloud/releases/download/v0.0.57/install.sh &&
  echo "82d5226c29a9b2116116fca1ff4bb06eec2e2bf673d324cee7604302764e42f9  $f" | sha256sum -c && bash "$f"'
```

## Setup, Lost Devices, & MCP (only when requested)

- **Providers** (agree on device/folders/settings first; `--no-settings` skips settings; separate account for family/friends): `init --provider omacloud` (1 GB free + 20 MCP preview calls; `100gb` $3.99/mo or $39/yr, `500gb` $9.99/mo or $99/yr, 14-day trial + unlimited hosted MCP), `gdrive`, `dropbox`, `r2 --account <id> --bucket <name> --access-key-id <id>`, `hetzner --location fsn1`, `s3 --endpoint <url>`, `folder --path <dir>` (hard links: ext4/btrfs/NFS). Join: `join-code` -> `OMACLOUD_JOIN_CODE=... omacloud init` -> `devices approve <fp>` (or `OMACLOUD_RECOVERY_CODE` + `--provider`).
- **`.nosync` (`held`):** iCloud folders default off; opt in per machine with `choose '<folder>' sync` (keep off where iCloud syncs).
- **Lost device:** `devices revoke <fp> --lost --yes`. Follow-up: Dropbox auto-revokes once peers switch; Google Drive revokes immediately -> peers run `bucket set-key --here-only`; S3 -> new key -> `bucket set-key` -> delete old key after `bucket status` shows all switched.
- **Browser & MCP:** `web link` (5m QR/link + uploads) or `web code` (read-only, GDrive). Hosted MCP (`https://omacloud.computer/mcp`, offline-capable): owner approves via `mcp approve <CODE>` in terminal or app **Connect AI…** (revoke at `/mcp/manage`). Local MCP: `mcp init --pair-only --enable` + `tailscale funnel`/`cloudflared` (owner runs `mcp pair`).
