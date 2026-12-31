import { bindings, defineConfig, triggers } from "cf/config";

export default defineConfig({
	worker: {
		workersDev: false,
		previewUrls: false,
		name: "omacloud",
		compatibilityDate: "2026-10-05",
		entrypoint: "src/index.ts",
		// no request logs or traces kept: the site collects nothing
		observability: {
			enabled: false,
		},
		domains: ["omacloud.computer", "www.omacloud.computer"],
		// the daily check of free storage (`daily` in src/paid.ts)
		triggers: [triggers.scheduled({ schedule: "17 4 * * *" })],
		// Static assets (/assets/*, /omacloud_web.wasm, /og-card.png, /overview.png, /manifest.json)
		// and unknown paths (404.html) are served directly from Cloudflare Assets with public/_headers,
		// without invoking the Worker. Only dynamic routes, /demo.mp4 (Safari 206 Range), and / (CSP hash)
		// run the Worker first.
		assets: {
			notFoundHandling: "404-page",
			runWorkerFirst: [
				"/",
				"/index.html",
				"/demo.mp4",
				"/api/*",
				"/subscribe/*",
				"/mcp",
				"/mcp/*",
				"/oauth/*",
				"/.well-known/*",
				"/google/token",
				"/files",
				"/files/",
				"/privacy",
				"/terms",
				"/subscribed",
				"/llms.txt",
				"/health",
				"/robots.txt",
				"/sitemap.xml",
				"/logo.svg",
				"/install.sh",
			],
		},
		env: {
			PUBLIC_URL: bindings.text("https://omacloud.computer"),
			ASSETS: bindings.assets(),
			// what the site keeps for accounts that ask (src/paid.ts): who
			// subscribed; and Stripe's keys. Without them the pages are all
			// there is.
			DB: bindings.d1({ name: "omacloud" }),
			STRIPE_SECRET_KEY: bindings.secret(),
			STRIPE_WEBHOOK_SECRET: bindings.secret(),
			// Omacloud, in SummonGhost's Stripe account; paid.ts says the price
			STRIPE_PRODUCT: bindings.text("prod_Vi20BYhmowpUXP"),
			// optional: the account subscribers' buckets go in, and a token that
			// may make R2 buckets there and the tokens that are their keys. With
			// both, storage is sold (storage.ts)
			CLOUDFLARE_ACCOUNT: bindings.secret(),
			CLOUDFLARE_STORAGE_TOKEN: bindings.secret(),
			// optional: what network addresses are hashed with (HMAC) to count
			// the free storage each asks for. With it, 1 GB is free
			ADDRESS_KEY: bindings.secret(),
			// Omacloud's Google Cloud Desktop OAuth client (`omacloud-510708`):
			// Google requires client_secret even with PKCE, kept here so the
			// public source repository stays secret-free and reproducible.
			GOOGLE_DRIVE_CLIENT_ID: bindings.text("637980067855-9t48n60218p3f1pgb6jcb76u0a540rgo.apps.googleusercontent.com"),
			GOOGLE_DRIVE_CLIENT_SECRET: bindings.secret(),
			// Secret key used with per-token D1 server_half (HKDF) to seal remote MCP OAuth tokens.
			// Vault keys are never stored at rest in D1.
			MCP_TOKEN_KEY: bindings.secret(),
			// Optional comma-separated account_hash values allowed on hosted /mcp without a Stripe plan
			// (e.g. operator or directory reviewer test accounts).
			MCP_ALLOW_ACCOUNTS: bindings.secret(),
			// Optional OpenAI Apps / Plugins domain-ownership verification token served at
			// `/.well-known/openai-apps-challenge`.
			OPENAI_APPS_CHALLENGE: bindings.secret(),
		},
	},
});
