# Omacloud

Your files, settings, agents and keys, the same on every [Omarchy](https://omarchy.org)
computer, end to end encrypted.

The folders you choose (Desktop, Documents, Pictures, Music, any other in
home) sync in place, as iCloud does. Omarchy settings, your AI agents'
instructions, skills and settings, Chromium's bookmarks and extensions, Wi-Fi
networks, package lists and ssh and gpg keys follow. Earlier versions and
deleted files come back.

![The Omacloud app's overview: sync is up to date, and each folder of home has a switch](docs/overview.png)

## Install

On Omarchy (x86_64 or aarch64):

```sh
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/omacloud/releases/download/v0.0.41/install.sh &&
  echo "effc7407cadcd99025e3df4019076ae27e071bdc80ea6c1cb24d04cb5cf20b5b  $f" | sha256sum -c && bash "$f"'
```

Root downloads the installer to a file of its own, checks it is the file this
page was written for (its SHA-256), and runs that same file, so nothing
unchecked runs as root, and nothing can change it in between. Then open
Omacloud (Super+Space, then Omacloud) to set it up.

## Set up

On the first computer, open Omacloud and pick where the encrypted copy
lives. Your own Google Drive (with your Google One storage) or Dropbox costs
nothing more: click Set Up With Google Drive or Set Up With Dropbox, or run one
of these and allow Omacloud in your browser:

```sh
omacloud init --provider gdrive
omacloud init --provider dropbox
```

Or let Omacloud keep it: click Use Omacloud's Storage, or run this:

```sh
omacloud init --provider omacloud              # 100 GB; --plan 500gb for 500 GB
```

It opens Stripe's payment page, and setting up goes on by itself once the
subscription is paid for ([below](#storage-at-omacloud)).

Or use a bucket: make a private one and a key that reaches it at your provider
([docs/providers.md](docs/providers.md) has the steps), then:

```sh
omacloud init --provider r2 --account <cloudflare account id> \
  --bucket <name> --access-key-id <id>
omacloud init --provider hetzner --location fsn1 --bucket <name> --access-key-id <id>
omacloud init --provider s3 --endpoint <url> --bucket <name> --access-key-id <id>
```

It asks for the key's secret (or takes it from `OMACLOUD_SECRET_ACCESS_KEY`).

Or keep it at home, in a folder on a USB drive or a NAS's share (one with hard
links: ext4, btrfs or NFS; [docs/providers.md](docs/providers.md#a-folder-a-drive-or-a-nas)
says what that gives and doesn't):

```sh
omacloud init --provider folder --path /run/media/$USER/Backup
```

Either way it checks that the storage can hold an account, and shows your **recovery code**
once: write it down and keep it offline. With it you can add a computer when
no other is at hand and recover everything; without it and without a
computer, nobody can.

To add another computer, run `omacloud join-code` on one that's set up (or
the app) and give the code to the new one privately: it holds the
key to your storage, though it can't open your files. On the new computer,
with the code in `OMACLOUD_JOIN_CODE` (or in the app):

```sh
read -rs OMACLOUD_JOIN_CODE && export OMACLOUD_JOIN_CODE
omacloud init                          # asks to join, and shows this computer's fingerprint
omacloud devices approve <fingerprint> # on a computer already in, after comparing fingerprints
```

With no other computer at hand, the recovery code gets a computer in without
approval: `omacloud init` with `--provider` and the rest as above, and the code in
`OMACLOUD_RECOVERY_CODE`.

Secrets never go on the command line: the recovery code, the join code and
the key's secret come from `OMACLOUD_RECOVERY_CODE`, `OMACLOUD_JOIN_CODE` and
`OMACLOUD_SECRET_ACCESS_KEY`, which `read -rs` fills without echo or shell
history.

Without a bucket, `omacloud init --repo <path> --coordinator <directory>`
keeps the repository and the records that keep computers in step in two
directories you share yourself, for development.

## How it keeps your data

Everything is encrypted on your computer before it leaves it: the storage
only ever holds what it can't read. Underneath it's plain restic, so you can
always restore without Omacloud. [docs/design.md](docs/design.md) explains
how it protects your data.

Storage is your choice. Omacloud can keep it for you: 100 GB for $3.99 a
month or 500 GB for $9.99, with nothing to set up ([below](#storage-at-omacloud)).
Or use your own: your Google Drive (including a Google One subscription), your
Dropbox, an S3 bucket at Cloudflare R2, Hetzner or any other provider with
create-only writes, or a folder on a drive or NAS of yours
([docs/providers.md](docs/providers.md)). Then you pay your provider, if
anything, and Omacloud is free. Either way the storage holds only what your
computers encrypted. Your family and friends each get an account of their own
([below](#family-and-friends)).

## Made for your AI agents

Omacloud is AI first: tell the agent you use (Claude Code, Codex, pi,
opencode, Antigravity) what you want, such as "bring back the draft I deleted
last week" or "set up my new laptop like this one", and it does it through the
`omacloud` command ([below](#agent-skill)). What you taught your agents follows
you too: their instructions, skills and settings, and Claude Code's memory.

An agent that isn't on your computers (claude.ai, one on your phone) can
reach your folders too, through a connector: `omacloud agents connect`
(every folder you sync, or only those you name). It's there only if you set it
up, and it's the one thing here that reads your files without you at it:
once an agent you gave its passphrase to signs in, the connector opens
them. With storage at Omacloud, Omacloud runs it; otherwise it runs in your own
Cloudflare account: [docs/cloud-agents.md](docs/cloud-agents.md) says what it
trades.

Omacloud has no AI of its own, and no analytics. On your own storage there's
no account with us, and unless you ask for it nothing of yours reaches a
server of ours: Omacloud talks only to your storage, and omacloud.computer
serves the installer and the browser page. `omacloud export` gives you the
plain restic command that restores everything without Omacloud.

## Where the package comes from

Where Omarchy's own `[omarchy]` package repository carries Omacloud, the
installer installs it from there, as do Install > Service > Omacloud in the
Omarchy menu (where it's listed) and `omarchy pkg add omacloud`. Otherwise
it adds Omacloud's signed package repository for your architecture (key
fingerprint `5213 0299 581D AD68 5226 900C A89C A1A6 A1E7 4251`) and
installs from that. Either way `omarchy update` keeps it current.

If you installed from Omacloud's repository and Omarchy's comes to carry
Omacloud, run the install command again: it switches you over and removes
the repository and Omarchy hook it added. pacman takes a package from the
first repository that has it, and `[omarchy]` comes first, so Omacloud's
own would go unused. New versions then reach you once Omarchy publishes
them, which can be a day or more after a release here.

Releases use separate signed package databases for x86_64 (`[omacloud]`)
and aarch64 (`[omacloud-aarch64]`). The installer selects the native
architecture and, on ARM, removes the incompatible repository left by
older installers. This requires a release containing both architectures;
releases through 0.0.13 contain x86_64 packages only.

To build locally on either architecture, run as your desktop user with
Rust/Cargo and the base-devel tools installed:

```sh
git clone https://github.com/ferdousbhai/omacloud.git
cd omacloud/pkgbuild
makepkg -si
```

Locally built packages must be rebuilt from an updated checkout to receive
new versions until you install the signed repository.

## Storage at Omacloud

A subscription: 100 GB for $3.99 a month, or 500 GB for $9.99, paid through
Stripe. Omacloud keeps a bucket for your account at Cloudflare R2, with a key
that reaches that bucket alone, and your computers read and write it
directly. Your files are encrypted on your computers first, so Omacloud
can't read them. The subscription also has Omacloud run your connector for
agents ([above](#made-for-your-ai-agents)).

- `omacloud subscription` shows where it stands; `omacloud subscribe --plan
  500gb` moves to the larger plan, and Stripe charges the difference for the
  rest of the month.
- When the storage is full, changes made on your computers wait, and changes
  from your other computers still come in. The bar says so.
- Your recovery code alone gets you back in, on a new computer with nothing
  else: `omacloud init --provider omacloud` with the code in
  `OMACLOUD_RECOVERY_CODE`.
- It renews each month until you end it with `omacloud subscription manage`.
  **When it ends, the storage is deleted**, with every version in it; the
  files on your computers stay. To keep everything, copy it to storage of
  your own first: `omacloud export --to`.

## Keyboard

Everything in the Omacloud app is reached with Tab and pressed with Enter or
Space, and Escape closes a dialog or goes back a page of setup. Its shortcuts
are Ctrl and a key, since setup and the dialogs are typed into, but for `?`,
which does nothing while you type in a field; while a dialog is open they wait
for it to close.

| Key | Does |
|---|---|
| `?` | Shows every shortcut (not while you type in a field) |
| `F1` | Shows every shortcut |
| `Ctrl+Q` | Quits. A command still running finishes first |
| `Ctrl+W` | Closes the window |
| `Ctrl+1` | Overview |
| `Ctrl+2` | Devices |
| `Ctrl+3` | Omarchy (settings sync) |
| `Ctrl+4` | Keys |
| `Ctrl+5` | Recovery |
| `Ctrl+R` | Syncs now |
| `Ctrl+D` | Overview: shows Recently Deleted |
| `Ctrl+P` | Overview: opens your files on a phone |
| `Ctrl+B` | Overview: starts background sync, when it isn't running |
| `Ctrl+J` | Devices: shows a join code |
| `Ctrl+S` | Keys: saves this device's secrets (it asks first) |
| `Ctrl+Enter` | Setup: goes on, as the page's highlighted button does |

## Family and friends

Each person gets an account of their own. On Google Drive or Dropbox they run
`omacloud init --provider gdrive` or `omacloud init --provider dropbox` on their
computer and sign in to their own account, with no invite needed. With buckets,
each has a bucket of their own, and you can do the setting up. Sharing one
account wouldn't do: every computer of an account reads all its files and Wi-Fi keys.
Separate storage also means a computer that's lost or infected can't reach anyone else's backups.

1. At your provider, make a bucket for them and a key limited to it.
2. Run `omacloud invite` with that bucket, as for `init` above. It checks the
   bucket and prints a code; pass it privately.
3. They run `omacloud init` with the code in `OMACLOUD_JOIN_CODE`, or paste it
   into the app. They get a recovery code only they hold.

You pay for their storage, and neither of you can read the other's files. A
recovery code you keep for them is the one thing that would change that, so
let them keep it, or split it (below). Using the same invite again on another
of their computers asks to join their account, as a join code does.

On Hetzner, a key reaches every bucket of its project, so give each person a
project of their own ([docs/providers.md](docs/providers.md)).

## What syncs

- **Folders:** you choose, as on iCloud: setup shows switches for Desktop,
  Documents, Pictures, Music, Videos and Downloads with their sizes
  (Desktop, Documents and Pictures start on), and Overview has the same switches
  later, in one Folders list where your own folders sit beside the usual ones
  and Add a folder from your home has a switch for every other folder in your
  home. Every folder works the same way. Make a new folder in your home and a notification offers to
  sync it: click it. Switching one
  off on a computer keeps its files there and stops syncing it there only.
  Folders match by what they are, so a German computer's `Dokumente` is
  another's `Documents`. From the terminal: `omacloud choose Music sync` (or its path, `~/Music`),
  `omacloud choose Pictures off`, `omacloud choose Documents/Notes off` for
  a subfolder (see Choosing what syncs). Change these at any time: what comes back loses nothing. Skipping
  keeps the cloud's copy; `omacloud folders remove Documents` takes it out, and no
  computer deletes its files.
- **Every file, kept here or not, for experts:** `omacloud mount <empty folder>` shows
  all your folders there, read-only, including those skipped on this computer; each
  file is downloaded when it's opened. It needs `fuse3` (Omarchy has it); Ctrl-C or
  `fusermount3 -u <folder>` unmounts it. Your folders themselves always sync in place.
- **Not this file:** anything named like `name.nosync` stays on its
  computer, as on iCloud. So does a folder of home, or a folder directly in
  one, holding a file named `.nosync`: another program keeps it in sync there
  (iCloud for Omarchy puts one in `~/Documents/Notes`, `~/Documents/Reminders`
  and `~/iCloud Drive` while iCloud keeps them). To also sync one with Omacloud
  while keeping iCloud on, turn it on in Overview under Other syncs or run
  `omacloud choose Documents/Notes sync` (or `omacloud choose "iCloud Drive" sync`).
  That choice is per computer — other computers with `.nosync` leave it off so
  two syncs don't fight, and `.nosync` and `.icloud-notes/` never sync. When
  `.nosync` goes (`icloud leave`), the folder joins the others' copies and
  nothing on either side is deleted.
- **Move from iCloud:** with iCloud for Omarchy installed, the app's menu has
  Move from iCloud…, which hands Notes, Reminders, iCloud Drive or Photos to Omacloud
  for good on this computer (`icloud leave`). Optional: nothing is
  chosen to start with, and it waits until you type `leave`.
- **Omarchy settings:** the shared files in Omarchy's dots manifest
  (bindings, look and feel, terminals, `.bashrc`), never what's about the
  machine, like `monitors.lua`, `input.lua` (touchpad and keyboard) or the bar's
  `shell.json` (those are backed up only, below), and your shell's: `.bash_aliases`, `.inputrc`,
  git's settings, fish's `config.fish` and functions, Neovim, mise,
  lazygit, mpv and fastfetch (not `.bash_profile`, `.profile` or fish's
  `conf.d`, where installers add lines for one machine), herdr's
  config, the night light's hours and Omarchy's About and screensaver text.
- **Web apps:** the ones you installed through Omarchy (Install > Web App), with
  their icons: added or removed on one computer, they are on the others. Other
  programs' launchers stay.
- **Theme:** the Omarchy theme you chose. Changed on one computer, it's set on
  the others, as choosing it in the menu does; one not installed there waits.
- **AI agents:** what you wrote or chose for them: the settings, skills
  (theirs and `~/.agents/skills`), commands
  and themes of Claude Code, Codex, Gemini, Antigravity, opencode, pi, Grok and Copilot,
  and what Claude Code remembers of each project (its memory files). Their
  instructions for every project (`~/.claude/CLAUDE.md`, an `AGENTS.md` or
  `GEMINI.md` beside it, Omarchy's `~/.agents/AGENTS.md`) are each computer's
  own to begin with: backed up, so a computer taking its place gets them, and not
  written on another, where its tools and paths may not be. `omacloud choose
  ~/.claude/CLAUDE.md sync` on the computers that should share one makes it the
  same on them.
  Never their sign-ins, sessions, history, caches or databases: any credential,
  auth or token file is refused by name. API keys written into these settings
  files (a provider's `apiKey`, an MCP server's env or headers) sync with them,
  end-to-end encrypted; every computer of yours can read them. In skill folders
  only text files up to 2 MiB sync, without `node_modules`, `.git` or caches.
  What another program put there stays with the computer it's installed on:
  a file that says it's managed by a program, a skill a product installed
  (its folder holds a `.managed-by-<program>` file), and hooks that run
  something of that computer. A hook travels when what it runs does: its
  command names no file (`keep-going hook claude`), or only files that sync
  here, like a script of yours in `~/.claude/hooks` (write its path with `~`
  or `$HOME` if your user name differs between computers). One that runs a
  program's install or a checkout stays. That holds for Claude Code, Gemini,
  Antigravity, Codex and Cursor, and for Grok and Copilot a file at a time: one in their hooks folder
  syncs when every hook in it would. A file or folder linked in from elsewhere
  (a `CLAUDE.md` pointing at your notes, say) is left as it is, and `omacloud
  settings` lists it. Codex's trusted projects and pi's version note and device
  id stay with each computer while the rest of those files syncs. Edits on two machines
  merge; when they can't, the app asks which to keep.
- **Chromium:** bookmarks, search engines, browser settings and the
  extensions you added from the Web Store, for each profile (matched by
  name). Edits on two computers merge; the same bookmark or setting
  changed on both keeps one version, and every computer shows which for a
  week. Changes from another computer are written in once Chromium is
  closed. An extension from
  another computer installs at Chromium's next start; for profiles other
  than the first, the app offers it to install. History, passwords,
  cookies, open tabs and extensions' own data stay on each computer, as do
  the home page, startup pages and default search engine, which Chromium
  guards against change.
- **Wi-Fi:** saved networks and their keys, through NetworkManager, without
  root. A network saved with different keys on two computers keeps each
  one's key, until the key is changed on one of them: that new key then
  goes to all. Enterprise (802.1X) and WEP networks stay put, and with iwd
  Wi-Fi doesn't sync. Like everything else, the keys are encrypted before they
  leave the computer, and every computer of yours can read them.
- **Packages:** each computer's package list, so `omacloud packages restore
  --from laptop` installs what the laptop has and this one doesn't.
- **Keys:** `omacloud secrets save` (or Keys in the app) seals `~/.ssh`,
  `~/.gnupg` and token files to your recovery code. They travel with the
  rest, but only the recovery code opens them.

`omacloud settings` (and the app's Omarchy page) shows each of these and
how it stands: in sync, waiting for Chromium to close, extensions to
install, edits settled lately, a change to choose, or not available here
and why.

A fresh machine catches up in one go:

```sh
omacloud restore-machine --from laptop --yes  # settings, files, laptop's packages
omacloud secrets restore --from laptop --yes  # ssh and gpg keys: asks for the recovery code
```

**Computers that aren't the same** can share an account. What's about you
follows you; what's about the machine stays on it. Joining an account gives both
computers the union of their files: one held by only one of them reaches the
other, identical files stay one file, and two different files of the same name
are both kept, the older as `name.sync-conflict-<date>-<time>-<device>.ext`.
A setting that is the other computer's with lines added is taken as the longer
one, and the replaced one kept in the settings backups. Other settings that
already differ stay as each computer has them until you choose
(`omacloud settings`): this one's, the other's, or each keeping its own.

**Choosing what syncs.** Each computer chooses for itself, one of three for
every folder, group of settings and settings file:

| | |
|---|---|
| **synced** | the same on every computer |
| **backed up only** | kept, with its versions, from this computer; not synced |
| **off** | neither synced nor backed up from this computer |

```sh
omacloud choose                                # what syncs on every computer
omacloud choose Pictures off                   # a folder
omacloud choose wifi off                       # a group of settings
omacloud choose ~/.gitconfig backup            # a file only this computer uses
```

The app shows the same under Devices > What each computer keeps: a row per computer that opens to its folders and settings, each marked synced, backed up only or off. Files about
the machine (`monitors.lua`, `hyprland.lua`, `autostart.lua`, `input.lua`, the
bar's `shell.json`, Claude Code's `settings.local.json`) are backed up only, or
off; they never sync. An agent's instructions for every project (`CLAUDE.md`,
`AGENTS.md`) are backed up only until you choose sync for them. A computer taking
another's place gets the other's backed-up files with
`omacloud restore-machine --from thinkpad --replacing`, for 30 days after the
old one was removed too.

From then on a delete on one computer deletes on the others,
and stays in Recently Deleted for 30 days; name a file `name.nosync`, or switch its
folder off, to keep it on one computer.

## Versions and leaving

Earlier versions and deleted files stay for 30 days, the least of what
iCloud, Dropbox and Google Drive keep, which keeps what your account
stores small. Older ones thin out, as Time Machine's do: every version from
the last day stays, then the last of each hour for a week, then the last of
each day. So a file that lived only for an hour, more than a day ago, may
not come back. `omacloud versions notes.md` lists
a file's versions, and `omacloud restore notes.md --at 3` writes version 3
beside you as `notes.md.v3` (`--to` elsewhere, the file itself included). `omacloud deleted`
lists the files deleted in the last 30 days with the
version to restore, and the app's Recently Deleted, under Overview, puts
one back where it was.

## In a browser

[omacloud.computer/files](https://omacloud.computer/files/) opens your files in any browser: it reads them
from your storage and decrypts them there, so the site sees neither a file nor a key. It has your
folders (Files), every picture in them (Photos), what changed last (Recents), and what was deleted
in the last 30 days (Recently Deleted), each file to look at or download. To open it on
a phone, press Open on a Phone in the app (or run `omacloud web-link`) and point the phone's
camera at the code: nothing is typed. The link works for five minutes, for whoever has it. A computer
leaves the key to your storage and the password to your files in your storage for those minutes,
sealed, and the link carries what opens them, in the part of an address that's never sent to a
server. Signed in that way you can upload too: Upload, or drop files on a folder (up to 100 MB a
file), and Put Back in Recently Deleted returns a deleted file. The browser encrypts each one and
leaves it in your storage, and one of your computers takes it in within about a minute and syncs
it, so one of them has to be on. `omacloud web-code` prints a one-line code to paste instead, which only
reads; keep that one private, since it doesn't run out. A bucket needs one rule first
([docs/providers.md](docs/providers.md#reading-in-a-browser)); an account in Dropbox needs nothing.

A phone is for when you're away from your computers, so it can stay signed in: once it's open,
press Stay Signed In. From then on omacloud.computer/files opens your files there with the
phone's fingerprint or face (a passkey), with no new code; a browser that can't do that keeps
the keys behind the phone's own lock, and says so. Opened that way it reads; to upload, open it
with a new code from a computer. Your computers list the browsers that stay signed in
(Devices in the app, or `omacloud browsers`). Forget This Device on the phone ends it; for a
lost phone, Remove there (`omacloud browsers remove`) changes your keys, as for a lost computer.

The passkey a device makes when it stays signed in can open your files on your other devices too,
free: press Use on My Other Devices there, then Sign In With a Passkey at omacloud.computer on the
others, with nothing from a computer. Only if you press it: omacloud.computer then keeps what the
passkey sealed, which it can't open, and gives it to a browser that proves the passkey. It's the one
thing Omacloud's own server keeps for someone who doesn't subscribe, and Forget This Device removes it.

Leaving needs nothing from Omacloud: `omacloud export` prints the command that
has plain restic or rustic restore everything from your storage, with the
repository's password (and the bucket's key; Google Drive and Dropbox go through rclone), and `omacloud export --to <folder>` copies the
repository to a folder first.

## A lost computer

Remove it under Devices and choose It's Lost or Stolen (or `omacloud devices revoke
<fingerprint> --lost`, which asks first; `--yes` where nobody can be asked). It can't
sync anymore, and everything moves to a new encryption key only the remaining computers
get. On Dropbox that's all: Dropbox asks you to allow Omacloud again, and the old token
is revoked by itself once your other computers have switched. On Google Drive, Google
revokes the old sign-in right away (cutting off the lost computer immediately) and asks
you to allow Omacloud again; run `omacloud bucket set-key --here-only` on your other
computers to allow it there too.

A bucket's key takes two more steps, as the removed computer still holds it:

1. Make a new key at your provider, and run `omacloud bucket set-key
   --access-key-id <id>`. It reaches the other computers sealed to them.
2. When `omacloud bucket status` says every computer switched, delete the old
   key at your provider. The removed computer can't reach the bucket from then
   on.

Until then it could still delete what's there, as any computer with the key can: [docs/providers.md](docs/providers.md#delete-protection)
says how to make that harmless.

## Keeping the recovery code

Losing the recovery code with every computer locks you out. Keep a copy
with someone you trust, or split it among several: `omacloud recovery split
--threshold 3 --shares 5` makes five shares, any three of which rebuild it
(`omacloud recovery combine`).

## Agent skill

[plugin/skills/omacloud/SKILL.md](plugin/skills/omacloud/SKILL.md) teaches AI agents to install,
set up, and use omacloud. It is built into the CLI, and setting up or joining
an account installs it for you; to install or remove it yourself:

```sh
omacloud skill install   # ~/.agents/skills/omacloud, linked into ~/.claude/skills
omacloud skill remove
```

A new release refreshes the installed copy automatically; only a copy omacloud
wrote (marked `.managed-by-omacloud`) is ever changed. Codex, pi, opencode and
Antigravity read it from there, as Claude Code does.

An agent on a computer without Omacloud yet can have it as a plugin, which
also teaches it to install Omacloud. In Claude Code:

```
/plugin install omacloud --marketplace ferdousbhai/omacloud
```

In Codex:

```sh
codex plugin marketplace add ferdousbhai/omacloud
codex plugin add omacloud@omacloud
```

## Scripting

Every command prints text on a terminal and a JSON envelope when piped:
`{"ok":true,"data":...,"summary":"..."}`. Only a result goes to stdout. A
failure exits 1 and goes to stderr: as
`{"ok":false,"error":{"code":"...","kind":"...","message":"...","hint":"..."}}`
on one line when piped or with `--json`, as `error:` and `hint:` lines in text
mode. `--json`
forces the envelope, `--styled` text, `--quiet` prints only `data`,
`--ids-only` one id per line (device fingerprints, version numbers, deleted
paths, folder, package and secrets device names) and `--count` the number of results; given
together, ids-only wins over count, count over quiet, quiet over json, json
over styled.

```sh
omacloud status --quiet | jq .synced_head
omacloud devices --ids-only
omacloud sync 2>&1 >/dev/null | tail -n 1 | jq -r .error.code   # what failed, if anything
```

The exit code is 0 when the command did what was asked and 1 when anything
failed. The error's `code` names the failure (`not_set_up`,
`recovery_code_rejected`, `not_found`, …) and its `kind` the class a script
usually branches on:

| kind | meaning |
|---|---|
| `usage` | invalid usage or request: a bucket that can't hold an account, a destructive command (`devices revoke`, `rotate`, `restore` over a file) without `--yes` where nobody can be asked, a secret asked for where no terminal shows it, an ambiguous fingerprint, already set up |
| `setup` | not set up (or set up on storage Omacloud no longer uses), not approved, settings sync off, or a bucket key, recovery code, join code or shares refused |
| `not_found` | not found: a device, a version, a package list, a secrets bundle |
| `unavailable` | out of reach: the storage, the network, or (for `restore-machine`, after its result on stdout) systemd |
| `error` | anything else |

Commands only ask (a secret, a confirmation) in text mode with stdin and
stdout on a terminal; elsewhere secrets come from the `OMACLOUD_*`
environment variables and confirmations
from `--yes`.

What prints a secret prints it only to your terminal, in text mode with
stdin and stdout on it, and refuses (`terminal_required`) as JSON or into a pipe: `init`
when it creates an account (the recovery code), `join-code`, `invite`, `web-code`, `web-link`, `export`,
`agents connect` (the connector's passphrase), and `recovery split` and `combine`
(`combine` reads its shares from stdin, so only its stdout must be a
terminal). Joining with a join code or the recovery code prints no secret
and works anywhere. This guards against accidents, such as a secret landing
in a script's or an agent's captured output; it is no wall against a program
that gives a command a whole terminal (see docs/design.md).

`omacloud watch`, which the systemd unit runs, keeps its own exit codes: 2
when this computer was removed, the account can't be verified, or the
computer was set up on storage Omacloud no longer uses (the unit doesn't
restart into that), 75 after an upgrade, a change to settings sync or a new bucket key (it
restarts into that), 1 for anything else.

## Configuration

```toml
# ~/.config/omacloud/config.toml (written by `omacloud init`, readable by you
# alone: it holds the key to your storage)
[limits]
# bandwidth = "5MiB"          # per second, if you set one; see below
# connections = 4             # parallel requests to the storage, if set
pause_on_battery_below = 20   # percent while discharging; 0 never pauses

[repo]                        # where the files are, with the bucket's key
repository = "opendal:s3"
```

`notifications = false` turns off the desktop notifications (a computer
asking to join, a setting that needs a choice, a new folder in your home to sync,
files arriving from another computer, this computer removed, your storage refusing its key).

## Bar widget

On Omarchy, a cloud in the bar shows how sync stands (in step, syncing, paused, or needing
you), and a click opens Omacloud. The Omacloud package puts it there by itself:
`omacloud bar off` takes it out, and `omacloud bar on` puts it back.

The widget is also an Omarchy plugin of its own (`ferdousbhai.omacloud`, `manifest.json` here),
for adding it by hand or from Omarchy's plugin marketplace:

```sh
omarchy plugin add https://github.com/ferdousbhai/omacloud --enable   # add it
omarchy plugin remove ferdousbhai.omacloud                            # remove it
```

It needs the `omacloud` package ([Install](#install)), whose daemon writes the line the widget
shows, and `omacloud open` for the click; with no daemon it shows that sync is stopped. Without
the package it says so, and a click opens this page's install section in the browser. It reads
that one file and changes nothing: no settings, no configuration of yours. A copy added this way
is yours to update (`omarchy plugin update`); `omacloud bar on` leaves it alone.

Ignore rules use gitignore syntax, from three places: built-in defaults
(editor swap files, desktop junk), `~/.config/omacloud/ignore` for this
computer only, and `.omacloudignore` at the folder root: syncing folders of
home (the default) that's `~/.omacloudignore`, for this computer too;
syncing one whole folder, it syncs, so every computer follows it. Ignored paths are neither pushed nor pulled.

The daemon runs at nice 10 with idle I/O priority. The bandwidth cap
holds on average across all transfers: each one, large or small, waits for
its turn at that rate, and after a quiet spell up to a second's worth goes
out at once. So it bites on large transfers such as a first sync, not on
everyday edits.

## Layout

[AGENTS.md](AGENTS.md#layout) says what each folder holds.
[CONTRIBUTING.md](CONTRIBUTING.md) covers building, testing and releases;
the issues hold the work ahead.

## Optional Recall search

With [Recall](https://ferdousbhai.com/recall) installed, **Open Recall**
under Overview searches your files by meaning: the folders Recall's own
settings select, which Omacloud doesn't choose for it. Recall's model
weights and partial downloads don't sync. Without Recall nothing changes,
and Omacloud never installs or contacts it otherwise.
