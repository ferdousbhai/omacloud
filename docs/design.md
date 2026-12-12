# How Omacloud works

Omacloud keeps Desktop, Documents and Pictures (and any folder of home you
add) in sync on every Omarchy computer, with Omarchy settings, package lists
and ssh and gpg keys alongside, earlier versions and deleted files kept
for 30 days (every one from the last day, then one an hour for a week, then
one a day), end to end encrypted.
This page describes what protects your data and what each party can and
can't do. The source files named here hold the details, and
[format.md](format.md) what is in the storage, record by record.

## Where it's stored

Everything lives in your Google Drive, your Dropbox or a bucket you choose: a
restic repository with the files, and beside it, under `omacloud-coordination/`,
the records that keep your computers in step. Google Drive, Dropbox or any S3
store with create-only writes works ([providers.md](providers.md)); `omacloud
init` checks for them before an account depends on them (`BucketCoordinator::check`,
`GdriveCoordinator::check`). Omacloud runs no storage
and no service an account depends on. `omacloud init --provider folder --path
<folder>` keeps both in a folder of a drive or NAS instead, as directories
(`DirCoordinator`), and `--repo <path> --coordinator <dir>` does for development
and tests. Either way
the storage sees only encrypted objects, and nothing below depends on trusting
it.

## Storage: plain restic

Files live in a restic repository, written through
[rustic_core](https://github.com/rustic-rs/rustic_core) (`repo.rs`). Restic
encrypts contents, file names and directory structure (AES-256-CTR with
Poly1305-AES), deduplicates, and keeps each version as a snapshot, for 30
days: once a day the lowest-key member among those standing on a version
from the last 30 days (the lowest of all when none is), if its daemon runs,
forgets older ones (`Engine::tidy`), keeping the one each member last synced (recorded in the
`synced` records) and the one the window opens on, deletes the heads of
those it forgot below where every member stands (Coordination, below),
and prunes with rustic's lock-free two phases (packs younger than a day are left alone,
packs marked for deletion wait a week, so data a computer takes up again
in the meantime is kept). Two
patches (`vendor/rustic_core/OMACLOUD.md`) pad pack files to Padmé sizes, so
an object's size says little about the files in it, and let a sync rewrite
one subtree of a snapshot without walking the whole folder.

Because it's plain restic, you can always leave: `omacloud export --to
<folder>` copies the repository to a folder and prints its password, and
restic or rustic restores everything without Omacloud; without `--to` it prints
the command that restores from the bucket directly (from Dropbox, through rclone).

## Keys

- **Recovery code.** 28 characters, shown once when the account is created.
  It derives the account's root key (`devices.rs`), which never lives on a
  computer. With it you can add a computer when no other is at hand, and
  recover the account.
- **Device keys.** Each computer has its own signing key. The account's
  computers form a signed, hash-chained device chain: the root signs the
  first computer, and after that a computer counts only if the root or an
  existing member signed it in. A new computer is approved by comparing the
  fingerprint it shows with the one on the approving computer.
- **Repository keys.** The repository password is sealed to each member
  computer and to the root (`epoch.rs`). Rotating (`devices revoke --rotate`
  or `--lost` when removing a computer) starts a new *epoch*:
  a new repository with a new key, sealed only to the remaining members,
  with every kept snapshot copied over so history stays readable. A
  removed computer keeps only what it had already seen.
- **The bucket's key.** Every computer of an account holds it, in a config
  file only its owner can read, and a join code carries it. It reaches
  encrypted objects only. `omacloud bucket set-key` publishes a new one sealed
  to each member and the root, signed, beside the other records (`bucket_key.rs`).
  Each switches on its next sync and says so; once all have, the old key is
  deleted at the provider, which cuts off a removed computer. On Dropbox the key is
  a refresh token: allowing Omacloud again makes a new one, and the computer that did
  it revokes the old one once all have switched. On Google Drive the key is also a
  refresh token: Google revokes the whole grant at once, so cutting off a lost computer
  revokes the old sign-in immediately and then asks to allow Omacloud again; the other
  computers re-authorize with `omacloud bucket set-key --here-only`. With storage
  at Omacloud, each computer also leaves the record of the key in use with
  omacloud.computer, which keeps it sealed. A computer whose key was taken back takes
  the newest from there, or asks for a new one once a subscription gives room.
- **Secrets bundle.** ssh and gpg keys never sync as files. `omacloud secrets
  save` seals them to the root (`secrets.rs`), so only the recovery code
  opens them: no computer, not even a member, can read another computer's
  keys.

## Coordination: signed history

Computers agree on the latest version through a chain of *heads*
(`head.rs`). Each head names a snapshot, links to the previous one by hash,
records the device chain position its signer saw, and is signed by the
computer that pushed it. Every computer remembers the last head it verified,
so whoever can write to the storage can't roll history back, withhold it,
fork it or forge it without the other computers noticing.

A computer that knows a head takes every head after it, each linked by hash
to the one before, and refuses a missing one, a rolled-back latest or a
fork. A joining computer knows no head, so it has nothing to hold a rollback
or a withheld tail against, whatever it reads: that was so when it read
every head from the first, and is so now. It takes the latest head, checked
alone (`HeadTracker::catch_up`), when a computer that is a member now signed
it, so joining reads one head however long the history is. The heads before
it would tell it nothing more: whoever can write to the storage could always
delete them, and a head still takes a member's key to sign. When the latest
head's signer has been removed, the joining computer reads the heads still
kept instead, and checks each against the one before, so a removed computer
that kept its key still can't add a head naming the device list from before
its removal once a member has pushed after it (`StaleDevices`). What a
removed computer could do before, it still can: with write access too,
delete every head after its removal, add its own, and have a joining
computer take it. A new key to the storage (`omacloud bucket set-key`) is
what takes write access away.

Tidying deletes the heads of the versions it let go
(`Coordinator::forget_heads`), never the latest and only below where every
member last synced (a member with no `synced` record keeps them all), so no
member has a deleted head to read one by one again. Read across a deleted
head (the joining computer above, and `versions`), each head is checked
against the one before for its signature, device list and epoch, and for its
hash link where it directly follows it (`head::check_kept`). Whoever can
write to the storage could always delete heads; what's new is that a gap
below every member is taken, and only by readers that knew no head there. In
a gap a head stands on its signature alone, which a computer removed since
could still make if it kept its key, and with the repository's key it could
make the version too. So a head counts there only when a member now signed
it, or a later head that counts links to it (`Engine::vouched_for`); one
that doesn't isn't shown or copied by a rotation, and tidying deletes it. A
version a removed computer pushed while it was a member drops out of
`versions` that way once tidying has deleted the head after it. A forged
`synced` record can make tidying delete heads a member still needs; that
member then refuses to sync, as it does when the heads are deleted by hand.
In a bucket, heads before where a computer first found their end are read as
a listing finds them, never looked for by number, so a gap reads as deleted
heads; only names zero padded as entries are written count, and the latest
must hold its own seq, so a stray entry far ahead is still refused. In
Google Drive each entry names the next one's ID, so heads stay there.

The heads a computer fetched or pushed are kept beside its state
(`state.heads.jsonl`), so `versions` and tidying fetch only those after the
last kept. What's kept is checked again each time, as if fetched, and read
whole again when it isn't this account's chain.

The heads, device chain and epoch records are append-only logs
(`head.rs`'s `Coordinator`), objects in the bucket (`bucket.rs`) or files in
Google Drive (`gdrive.rs`). Appending is a create-only write (`If-None-Match: *`,
Dropbox's add mode, or Google Drive's pre-generated file IDs via `files.generateIds`,
where each entry carries the next entry's ID in `appProperties.next_id` and Drive
refuses a taken ID with 409 Conflict): the storage refuses it if another computer
took that position first, which makes it a compare and swap.
In a folder they are files in a directory (`DirCoordinator`), each
hard linked into place so a taken name fails; an account whose folder isn't
there (a drive unplugged) is left alone, never made again where it mounts. Every write the others need also rewrites an
object named `changed`; a computer reads it and syncs when it moves, with a
full sync now and then regardless. It reads every ten seconds while anything moved
in the last ten minutes, then every minute, and after half an hour every fifteen
minutes, with the full sync backing off from ten minutes to an hour; waking from
sleep counts as something moving. A computer that hears every other one's doorbell
(below) reads it only twice a day and on waking: the bell tells it when to look.
A computer that wrote the marker itself knows it, and doesn't sync to hear its own
news. Local changes are pushed after a second of quiet, and a folder that never goes
quiet in batches: five pushes at once, then one every three minutes, since each push
is a dozen requests to the storage and a sync on every other computer. Past 200
versions in a day, from all the account's computers, a push waits fifteen minutes,
and past 400 an hour: a backstop, kept on disk across restarts, as one noisy file is
held back on its own: a file pushed more than ten times in an hour (something keeps
rewriting it: a log, a cache, an app's state) goes up at most every 30 minutes, while
everything else goes up as before. A pull still compares it, so another computer's
change to it makes a conflict copy rather than writing over it. It's ordinary again
after an hour without a change. The person is notified once, and the notification can
hand the file to Omarchy's coding agent (`omarchy-agent`), as Omarchy does with a
crash; `omacloud status` lists it (`noisy`) for any agent.

A computer that pushed also rings the others' doorbells (`doorbell.rs`), so they
look at once instead of at their next read: a UDP packet to each online Tailscale
peer, and to the addresses on the same local network the others publish with
their choices. It carries no file data, and nobody can forge or link one without
the repository password: a fresh nonce and a tag made with it. Omarchy's firewall
refuses what comes in unasked, so each computer greets the others every twenty
seconds from the port it listens on (41760), which makes the others' packets
replies. Inside each packet, masked afresh with its nonce, is which computer
sent it and the newest head it has, so a computer counts the others it heard in the
last 70 seconds without an onlooker being able to follow one between networks, and
syncs when a greeting shows a newer head than its own: a lost ring, or a push made
out of reach, is made up within twenty seconds of the two hearing each other. A computer the bell doesn't
reach still finds the change by reading `changed`; the storage stays the only place
anything is read from.

## In a browser

Omacloud in a browser (omacloud.computer) is a static page: it reads the
repository from the person's bucket and decrypts it in the tab (`web/`,
`crates/omacloud-web`), so it needs what a computer has, the bucket's key and
the repository's key. A computer hands them over with a web link
(`omacloud web-link`): it seals them under a random seed, leaves that in the
bucket under `omacloud-links/`, and shows a link to the page with the seed and
a presigned address of the object, good for five minutes, after the `#`, which
a browser sends to no server (in Dropbox, an address Dropbox gives for the
file, which works until the file is removed). So the storage holds only what it can't read, the
site sees nothing, and the link opens nothing once the object is removed (when
the command ends, or by the next link). For those five minutes the link is as
good as the keys, so it's shown as a code for a camera and only to a terminal.
A web code (`omacloud web-code`) holds the same, to paste, and doesn't run out.
An account in Google Drive opens only with a web code, and only to read:
Google Drive gives no address a browser reads without signing in, and its
computers look in no inbox there.

Both carry the current epoch's master key, not the repository password: the
page opens the repository with it and works out nothing, where the password
would cost scrypt (a third of a second and 128 MiB on a laptop, more on a
phone), a listing of `keys/` and a read of a key file. The key has the same
power as the password, and like it dies with a key rotation (`epoch.rs`): a
code made before one opens nothing after it. The page still opens with the
password, for what `omacloud export` prints and codes made before this.

The page runs whatever the site serves, so using it trusts the site's code that
day, as any web app does; the computers' sync never depends on it.

No browser stays signed in: the keys are in the tab until it closes or
Lock is pressed, and the next visit takes a new link or code.

A browser holds no device key, so it can't push a version. To upload, it
leaves each file in the bucket, in `omacloud-inbox/`, sealed with the
repository's key, and a computer's daemon takes it in: saves it into the
folder, never over a file that's there, and the next sync carries it
(`inbox.rs`). What a computer takes in must stand on a member's word: a drive
link carries a signing key made for that session and the linking computer's
signature over it, good for twelve hours; the page signs each file's path and
hash with the key; the daemon checks both signatures, that the signer is still
a member, and that the bucket wrote the object before the key ran out. So
whoever holds the bucket's key and the repository's password, as a removed
computer does until the key changes, still can't put a file on your computers.

## Accounts and people

One person is one account: a recovery code, a device chain, a repository. Every
computer of an account can read all of it, so a family isn't one account. Each
person uses their own Dropbox, or a bucket and key of their own, and sets up
their own account, with a recovery code only they see. Whoever made the bucket
holds its key and can delete what's in it, as a provider can, but can't read
it. A join code names its account, and refuses a bucket holding another.

## Settings

Omarchy's dots manifest lists which files of home are shared between
machines and which stay local (`settings.rs`). The rule is that what's about you
follows you and what's about the machine stays on it, so Omacloud's own entries
keep `input.lua` and the bar's `shell.json` backed up only over Omarchy's
manifest: a local or machine entry wins, and a shared copy already in the
repository reaches no computer. Omacloud syncs the shared
ones, inside the same encrypted history, with three-way merges and a backup
of anything it replaces. A change made on two machines that doesn't merge is
held for you to choose (Keep Mine, Keep Theirs, or Keep Each).

A third kind sits between shared and local: settings backed up only
(`machine` entries, and shared files a computer chooses to back up only
with `choose`, listed in its config, as are the files it turns off). They are stored under
`.omacloud/machines/<device key>/` (names can repeat; keys can't), so they have versions and survive the
computer, but each computer writes only its own folder and never applies
another's; older versions ignore the folder, and their pushes leave it as it
is. `restore-machine --replacing` copies another computer's into home, from the
latest version that has them: removing a computer deletes its folder, so its
files live on only in the history. A computer that keeps its key (its state lost, say)
meets its old folder as it meets shared settings: a three-way merge, or a held
choice, never a conflict copy beside live config. A file
a computer keeps stays shared for the others, and shared again it is compared
afresh, so two copies that differ wait for a choice, unless one is the other
with lines added: without a common version that is the one change taken
unasked, the longer copy, the replaced one going to the backups. Settings sync stands down
when another dotfile manager owns those files. Omacloud's own entries
(shell dotfiles, AI agents' settings and skills) add a `dir/**` form for
whole folders: text files only, at most 2 MiB, never through a symlink,
`node_modules`, `.git` or a cache. Whatever the manifest says, a file named
like a credential, auth file or token never syncs as a setting; keys
written inside a synced settings file sync with it, encrypted like
everything else. A link among Omacloud's entries is skipped, and only a
link among Omarchy's own makes settings sync stand down. Codex's
`config.toml` and pi's `settings.json` sync as documents without their
machine-only parts (`agents.rs`).

Chromium's profiles and the saved Wi-Fi networks aren't files to copy, so
they sync as documents (`merged.rs`): each computer reads the app's own
store into a canonical document (bookmarks by guid, search engines by
Chromium's `sync_guid`, an allowlist of plain preferences, the set of Web
Store extensions; networks by name and security), merges it three ways
against the last synced version, and writes the result back into the app.
A merge always settles: what one side changed wins over what it left
alone, an edit beats a delete, and the same thing changed on both sides
keeps the merging computer's version and says so in a record each
computer keeps in the synced tree, so the computer whose edit gave way
shows it too. A document is written back only after the app is read
afresh: whatever changed there since the last look merges in first, and
one that can't be read right then isn't written. Chromium is written only while it's closed
(`chromium/`); preferences Chromium guards with a MAC are never touched.
Wi-Fi goes through NetworkManager as the user at the desktop
(`wifi.rs`), keys on `nmcli`'s standard input. These documents are in the
same encrypted history as everything else: the storage can't read them,
and every computer of the account can, Wi-Fi keys included.

## What each party can see

- **Your storage provider, and anyone with the bucket's key,** see encrypted
  objects, their sizes (padded), when they're written, and the addresses that
  reach them. They know whose bucket it is from your account with them. The
  records that keep computers in step are signed, not encrypted, so they also
  see your computers' names and fingerprints, and when each one pushed or asked
  to join. They can't read file contents, names, settings or keys, or forge
  history unnoticed. They can delete everything: see below.
- **Omacloud**, unless you use its storage or subscribe, sees nothing: it
  runs no service your data or your computers talk to. **With storage at
  Omacloud or a subscription** (`server/src/paid.ts`) it keeps the hash of a
  key your computer made, the bucket's name, the bucket's key sealed so only
  your computers open it, Stripe's ids for a subscription, and, for a day, a
  keyed hash of the network address that set up free storage.
- **A removed computer** keeps what it had synced before removal. With a new
  epoch it can't read what comes after; once the bucket's key changes and the
  old one is deleted it can't reach the bucket at all.

The remaining leaks are sizes, timing and addresses, at your provider.

## What can go wrong

Signed history means whoever holds the bucket's key can't change what you see
unnoticed; it doesn't stop them destroying it. A computer that's stolen or
infected holds the key, and could delete the bucket's objects. Against that,
the bucket needs delete protection (R2 bucket locks, object lock elsewhere;
[providers.md](providers.md#delete-protection)), which can't be set up from
here, because a key that could turn it on could turn it off. It's a step of
setting up a bucket, and the setup doesn't check for it. On Dropbox there's no such
lock: what's left is Dropbox's own deleted-files recovery, for as long as your plan keeps them.
The R2 arrangement providers.md gives, a lock on the whole bucket with the
sync records in a second, plain one (`--coordination-bucket`), hasn't been
tried against a real lock yet. Trying it should also settle whether
`RepoSpec::destroy`, which turns retries off for a refused delete, and
tidying's later retries behave well under one.

One bucket is one provider. A provider losing the bucket or closing your
account takes the backup with it, though every computer keeps its synced files.
Omacloud doesn't keep a second copy elsewhere yet.

Nobody but your computers and your recovery code can read file contents,
names, settings or keys, except what you let in yourself: a browser you
open your files in (above).

- **Programs you run, AI agents included,** can run `omacloud` as you. The
  commands that print a secret (the recovery code, a join code,
  a web code or link, the repository password) print it
  only in text
  mode with stdin and stdout on a terminal, and refuse as JSON or into a
  pipe, so it doesn't land in a script's output, a JSON consumer or an
  agent's captured output by accident. That is a guard against accidents,
  not a boundary: a program that gives `omacloud` a whole pseudo-terminal
  (as `script(1)` does, and some agent harnesses and tmux-based agents do)
  sees the secret. Checking stdin as well turns away the many harnesses
  that give a command a terminal for its output only. Beyond that, the
  installed agent skill tells agents never to run these commands; whoever
  lets a program act as them in a terminal trusts it with what that
  terminal shows.

## Known limits

- On Dropbox, the old refresh token is revoked only by the computer that
  changed the key, once every computer has switched. If that computer dies
  first, the old token stays live.

These cost requests to the storage, not correctness, and are left as they
are until there are numbers measured on R2 (the idle figures in
[providers.md](providers.md) are an estimate):

- Each sync round opens the repository again: one billed listing, of the
  index (its config is kept since 0.0.44).
- Each sync reads every epoch record again (`EpochChain::advance`).
- A computer lists a log only the first time it reads it; after that it
  keeps where each log ended and looks for new entries from there, one HEAD
  at a time, the four logs side by side (`look_ahead`).
- A computer writes its `synced` record each time its base moves.
- Reading a computer's grants lists all of `grants/`.
- Coordination reads with its own 16 readers, whatever the `connections`
  option says.

Considered and left alone: one storage layout for `DirCoordinator` and
`BucketCoordinator` (a larger redesign; they have drifted a little), and one
constructor for the storage operators that `BucketCoordinator` and the
vendored `rustic_backend` each build (they share the HTTP client, `net.rs`).

## Not yet

- A second copy in another bucket or at home, kept by Omacloud. Until then
  `omacloud export --to <folder>` makes one by hand.
- Key transparency for device keys (#40); until then, approvals compare
  fingerprints out of band.
- Direct computer-to-computer sync on a local network (#41).
- Online-only files (#7): a folder is either kept here in full or skipped,
  not freed file by file.
- Sharing with other people (#8, #15).
- Adding a person, or removing a computer, in one click on your own storage.
  The plan: the computer of whoever pays the provider keeps a credential that
  makes buckets and keys, in a file only its owner reads, as narrow as the
  provider allows and removable in one click. A stolen computer of theirs
  could then reach the family's buckets at that provider, though not read
  them.
- A phone app (#35); a phone's browser has the page above. Editing a file in a
  browser: it reads, uploads and puts back, and nothing more.
- An outside review of this design (#18).
