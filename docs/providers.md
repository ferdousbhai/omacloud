# Storage providers

Omacloud stores encrypted repositories in your own Google Drive, Dropbox, S3-compatible bucket, or local drive/NAS folder (in addition to Omacloud's hosted tier). On your own storage, Omacloud charges nothing; you pay only your provider. Give each person their own account/storage.

## Google Drive

Uses your Google Drive / Google One storage: `omacloud init --provider gdrive` (or Set Up With Google Drive in the app) and authorize in your browser. Requests the narrow `drive.file` scope: Omacloud sees only the `Omacloud` folder it creates, never other Drive files, Docs, or Photos.

- **Coordination:** Drive allows duplicate filenames and lacks path-based `If-None-Match`, so Omacloud coordinates using pre-generated Drive file IDs (`files.generateIds`, enforcing uniqueness via 409 Conflict).
- **Lost computer:** `omacloud devices revoke <fingerprint> --lost` rotates encryption and revokes Omacloud's Google OAuth grant immediately, cutting off the lost device at once. Because Google revokes all tokens under the grant, run `omacloud bucket set-key --here-only` on remaining devices to re-authorize. No object lock; Google Drive Trash is the only delete fallback.
- **Browser & export:** `omacloud.computer` opens Google Drive via `omacloud web-code` (read-only; no web links and no browser uploads). Leave via `omacloud export --to <folder>`, `omacloud export` (rclone: `rclone:gdrive:Omacloud`), or downloading `Omacloud` from drive.google.com directly for plain `restic`.
- **Own Google Cloud OAuth client:** Google requires a client secret for Desktop OAuth even with PKCE. Omacloud's built-in client routes token exchange/refresh through `omacloud.computer/google/token` (stateless pass-through; stores/logs nothing, holds no encryption key) to keep secrets out of public source and preserve reproducible builds. To bypass `omacloud.computer` entirely, create a Desktop OAuth 2.0 client in your own Google Cloud project with the Drive API enabled, set `OMACLOUD_GDRIVE_CLIENT_ID` and `OMACLOUD_GDRIVE_CLIENT_SECRET`, and run `omacloud init --provider gdrive`. Keep the same client ID for recovery: `drive.file` access is bound to the creating client.

## Dropbox

`omacloud init --provider dropbox` (or Set Up With Dropbox in the app) and authorize in your browser. Restricted to `Apps/Omacloud`.

- **Rate limits & desktop app:** Dropbox throttles writes (300 small files took ~20s up, ~30s down), so initial uploads are slower than S3. Exclude `Apps/Omacloud` in the official Dropbox desktop client so it does not mirror encrypted packs locally.
- **Lost computer:** `omacloud devices revoke <fingerprint> --lost` rotates encryption and prompts re-auth; the old token auto-revokes once all peers switch. No object lock (Dropbox deleted-files recovery only).
- **Browser & export:** works in `omacloud.computer` (both `web-link` with uploads and `web-code`) with no extra setup. Leave via `omacloud export [--to <folder>]` (rclone).

## S3 buckets

Requires create-only writes (`If-None-Match: *`); `omacloud init` tests and refuses buckets without it.

| | Cloudflare R2 | Hetzner Object Storage |
|---|---|---|
| Best for | Up to a few hundred GB, or per-bucket key isolation | Large libraries (~1 TB+) |
| Free tier | 10 GB/mo + generous request allowance | None |
| Paid | $0.015/GB-mo, free egress | Monthly base incl. 1 TB storage + 1 TB egress |
| Key scope | Single bucket | Whole project (create one project per person) |
| Delete protection | Bucket locks + `--coordination-bucket` | Object lock + `--coordination-bucket` |

**Request volume (estimated, unmeasured):** idle polling reads `changed` every 15m and runs a full sync hourly (10s / 10m while active): roughly <= 3,000 reads and ~2,200 listings/mo idle, dropping to < 100/mo when peers hear each other's doorbells over Tailscale/LAN. R2 bills listings as Class A (writes); its 10M reads + 1M writes/mo free tier covers idle use easily.

Keep buckets private and scope keys to the single bucket when supported.

- **Cloudflare R2:** create a bucket in the [Cloudflare dashboard](https://dash.cloudflare.com/?to=/:account/r2/overview), create an R2 API token with Object Read & Write on that bucket, and run:
  ```sh
  omacloud init --provider r2 --account <account-id> --bucket <name> --access-key-id <id>   # add --eu for EU jurisdiction
  ```
- **Hetzner Object Storage:** in [Hetzner Console](https://console.hetzner.com/projects), create a dedicated project per person, create a bucket without object lock, generate S3 credentials under Security, and run:
  ```sh
  omacloud init --provider hetzner --location fsn1 --bucket <name> --access-key-id <id>
  ```
- **Other S3:** `omacloud init --provider s3 --endpoint <url> --region <region> --bucket <name> --access-key-id <id>`. AWS S3, MinIO, and SeaweedFS support create-only writes; Backblaze B2 has been reported to reject them.

## A folder: a drive or a NAS

`omacloud init --provider folder --path <folder>` stores the encrypted account under `<folder>/Omacloud/` on a USB drive, second disk, or mounted NAS share.

- **Requires hard links** for create-only coordination: ext4, btrfs, and NFS work; exFAT, FAT, and most SMB shares are refused at `init`.
- **Joining:** run the same command on each computer pointing at its local mount path, then approve from an existing computer.
- **Unmounted drive:** sync pauses cleanly (`omacloud status` reports it missing) and never writes to an empty mount point; resumes automatically when remounted.
- **Limits:** stays in one physical location without an off-site copy, browser access, or a revocable storage key (use `omacloud devices revoke <fingerprint> --rotate` to rotate repo encryption).

## Delete protection

Every device holds the storage key, so a compromised device can delete bucket objects. Enable retention locks at your provider (Omacloud cannot enable them because a key that can set locks can remove them). Omacloud retries deletes that retention temporarily refuses.

- **Cloudflare R2:** create a second plain bucket and pass `--coordination-bucket <name>` (key must access both). Add a bucket lock rule covering the **whole** data bucket (e.g. 30-day retention), not a prefix, because key rotations create `omacloud-e<n>/` folders. Coordination records mutate in place and cannot live under a lock.
- **Hetzner:** create the data bucket with object lock enabled and a second plain bucket via `--coordination-bucket <name>` (Hetzner rejects create-only writes on object-locked buckets). Both share the same key.

## Reading in a browser

Dropbox and Google Drive need no setup for [omacloud.computer](https://omacloud.computer/) ([web/README.md](../web/README.md)). S3 buckets need one CORS rule allowing `https://omacloud.computer` (not needed on `--coordination-bucket`, which the browser never reads):

```json
[{ "AllowedOrigins": ["https://omacloud.computer"], "AllowedMethods": ["GET", "HEAD", "PUT"], "AllowedHeaders": ["range"], "MaxAgeSeconds": 3600 }]
```

Add this under R2 Settings > CORS Policy, or via `PutBucketCors` on other S3 providers. Omit `"PUT"` for read-only browser access. Without CORS, R2 serves requests without `Access-Control-Allow-Origin` and browsers block the response.
