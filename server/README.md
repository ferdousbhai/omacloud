# omacloud.computer

Cloudflare Worker (`cf` CLI, no Wrangler) serving:
- Static browser reader at `/` (`/files/` redirects there), built from `../web` and `../crates/omacloud-web` (`build-files.sh` -> untracked `public/`), served with strict CSP/security headers (`security-headers.ts`).
- Public pages (`src/pages.ts`): `/privacy`, `/terms`, `/subscribed`, `/llms.txt`, `/robots.txt`, `/sitemap.xml`, `/health`, `/logo.svg`, and `/install.sh` (redirects to latest release installer).
- `/google/token` (`src/index.ts`): stateless pass-through adding `GOOGLE_DRIVE_CLIENT_SECRET` for Omacloud's built-in Google Drive Desktop OAuth client (stores and logs nothing).
- Hosted R2 storage and Stripe subscriptions (`src/paid.ts`, `src/storage.ts`, D1).
- Hosted remote MCP (`src/mcp.ts`, `src/mcp-vault.ts`, `omacloud_web.wasm`): Streamable HTTP + OAuth 2.1 + PKCE + DCR + CIMD at `/mcp` and self-serve revocation at `/mcp/manage`. Included with paid plans (14-day free trial) when billing is enabled (open when self-hosted without Stripe secrets; `/mcp/manage` is always free). Reads R2/Dropbox/Google Drive/S3 directly even when user computers are offline; vault credentials are split-key sealed inside OAuth tokens and never stored at rest in D1.

Observability/logging is off and no cookies are set. BYO-storage users never contact the Worker beyond optional static pages or `/google/token`.

## Hosted storage and billing (`src/paid.ts`, `src/storage.ts`)

Accounts are keyed in D1 solely by the hash of a client-generated key (no email/name). Provisions one R2 bucket and one bucket-scoped key handed out once: 1 GB free (`FREE_BYTES`, requires `ADDRESS_KEY`; capped at 3 free accounts/day per HMAC-hashed IP or IPv6 `/64`, forgotten after 24h) or paid plans (`PLANS` in `src/paid.ts`, `STRIPE_PRODUCT` in `cloudflare.config.ts`; requires `CLOUDFLARE_ACCOUNT` + `CLOUDFLARE_STORAGE_TOKEN`). Stores bucket name, key ID, client-sealed bucket key record (for recovery), recovery-code-sealed account key, and Stripe IDs. Ended subscriptions holding > 1 GB have their buckets deleted; <= 1 GB stay free.

Daily cron (`daily` in `src/paid.ts`): expires IP hashes, revokes keys on free buckets > 3x quota, and deletes emptied ended buckets (inspect via `cf workers tail`). D1 schema lives in `migrations/` (apply via `cf d1 migrations apply <id> --dir ./migrations`). Without required secrets/DB, `/api/` and `/subscribe/` return 404 while static routes continue working.

## Secrets (`./set-secret.sh NAME`)

| Secret | Purpose |
|---|---|
| `STRIPE_SECRET_KEY` | Stripe API key for checkout and billing portal |
| `STRIPE_WEBHOOK_SECRET` | `/api/stripe` webhook secret (`checkout.session.completed`, `customer.subscription.updated`, `customer.subscription.deleted`) |
| `CLOUDFLARE_ACCOUNT` | Optional: Cloudflare account ID hosting user R2 buckets |
| `CLOUDFLARE_STORAGE_TOKEN` | Optional: token with `Workers R2 Storage: Edit`, `API Tokens: Edit`, `Account Analytics: Read` (enables hosted storage plans) |
| `ADDRESS_KEY` | Optional: HMAC secret for daily per-network free-tier rate limit (enables 1 GB free tier) |
| `GOOGLE_DRIVE_CLIENT_SECRET` | Optional: Desktop OAuth client secret for `GOOGLE_DRIVE_CLIENT_ID` (`omacloud-510708`) used by `/google/token` |
| `MCP_TOKEN_KEY` | Optional: 32-byte secret combined via HKDF with per-token D1 `server_half` to seal remote MCP OAuth tokens (enables `/mcp`, `/oauth/*`, `/mcp/manage`) |
| `MCP_ALLOW_ACCOUNTS` | Optional: comma-separated 64-hex `account_hash` allowlist permitted on hosted `/mcp` without a Stripe subscription (e.g. operator or directory reviewer accounts) |

## Commands and files

- `src/`: `index.ts` (routing, `/google/token`, cron), `pages.ts`, `paid.ts`, `storage.ts`, `security-headers.ts`.
- `cloudflare.config.ts`: Worker config (`cf`).
- `npm run check`: TypeScript check + Node unit tests (`test/*.test.ts`).
- `deploy.sh` (`npm run deploy`): runs `build-files.sh`, type-checks, and deploys via `cf`.
