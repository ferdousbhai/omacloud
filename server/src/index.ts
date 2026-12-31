// omacloud.computer: Omacloud in a browser, what the site keeps for accounts that ask (paid.ts), and the public pages.

import { d1McpStore, handleMcp } from "./mcp.ts";
import { type Paid, type UsageEntry, d1Store, daily, paid } from "./paid.ts";
import * as pages from "./pages.ts";
import { filesCsp, secureAsset, secureDocument } from "./security-headers.ts";

declare const __STYLE_HASH__: string | undefined;
const FILES_DOCUMENT_CSP = filesCsp(typeof __STYLE_HASH__ === "string" ? __STYLE_HASH__ : "");

// Static assets are served whole by Cloudflare Workers, without byte ranges;
// Safari plays <video> only from a server that answers Range with 206 Partial Content.
async function serveVideo(req: Request, env: Env): Promise<Response> {
	const head = req.method === "HEAD";
	const response = await env.ASSETS.fetch(new Request(req.url, { headers: req.headers }));
	if (response.status !== 200) {
		const errHeaders = new Headers(response.headers);
		errHeaders.set("X-Content-Type-Options", "nosniff");
		if (!head) return new Response(response.body, { status: response.status, headers: errHeaders });
		await response.body?.cancel();
		return new Response(null, { status: response.status, headers: errHeaders });
	}
	const headers = new Headers(response.headers);
	headers.set("X-Content-Type-Options", "nosniff");
	headers.set("Accept-Ranges", "bytes");
	if (!headers.has("Cache-Control")) {
		headers.set("Cache-Control", "public, max-age=86400, stale-while-revalidate=604800");
	}
	const [, first = "", last = ""] = req.headers.get("Range")?.match(/^bytes=(\d*)-(\d*)$/) ?? [];
	if (first === "" && last === "") {
		if (head) await response.body?.cancel();
		return new Response(head ? null : response.body, { status: 200, headers });
	}
	const rawLength = !headers.has("Content-Encoding") ? headers.get("Content-Length") : null;
	const knownSize = rawLength && /^\d+$/.test(rawLength) ? Number(rawLength) : null;
	const body = knownSize === null ? await response.arrayBuffer() : null;
	const size = knownSize ?? body!.byteLength;
	const start = first === "" ? Math.max(0, size - Number(last)) : Number(first);
	const end = first === "" || last === "" ? size - 1 : Math.min(Number(last), size - 1);
	if (start > end || start >= size) {
		if (body === null) await response.body?.cancel();
		return new Response(null, {
			status: 416,
			headers: { "Content-Range": `bytes */${size}`, "Accept-Ranges": "bytes", "X-Content-Type-Options": "nosniff" },
		});
	}
	headers.set("Content-Range", `bytes ${start}-${end}/${size}`);
	headers.set("Content-Length", String(end - start + 1));
	if (head) {
		if (body === null) await response.body?.cancel();
		return new Response(null, { status: 206, headers });
	}
	if (body === null && start === 0 && end === size - 1) {
		return new Response(response.body, { status: 206, headers });
	}
	const bytes = body ?? (await response.arrayBuffer());
	return new Response(new Uint8Array(bytes, start, end - start + 1), { status: 206, headers });
}

// Omacloud in a browser: / runs through the Worker so index.html gets its
// build-time SHA-256 style CSP and Cache-Control: no-cache. Static assets
// (/assets/*, /omacloud_web.wasm, /og-card.png, /overview.png, /manifest.json)
// are served directly by Cloudflare Assets via public/_headers, with this
// fallback preserving identical headers when invoked directly in tests.
async function files(req: Request, env: Env, url: URL): Promise<Response> {
	const response = await env.ASSETS.fetch(req);
	if (!response.headers.get("content-type")?.includes("text/html")) {
		const immutable = url.pathname.startsWith("/assets/") || (url.pathname === "/omacloud_web.wasm" && url.searchParams.has("v"));
		const defaultCache =
			url.pathname === "/og-card.png" || url.pathname === "/overview.png" || url.pathname === "/manifest.json"
				? "public, max-age=3600, stale-while-revalidate=86400"
				: undefined;
		return secureAsset(response, immutable, defaultCache);
	}
	// the page and what it loads change together: don't keep an old page
	return secureDocument(response, { "Content-Security-Policy": FILES_DOCUMENT_CSP, "Cache-Control": "no-cache" });
}

// Omacloud's mark (contrib/omacloud.svg), for where another site shows it.
const LOGO = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 -10 64 64"><path fill="#7aa2f7" d="M50 44H16a14 14 0 0 1-2.6-27.8A19 19 0 0 1 50.6 14 15 15 0 0 1 50 44z"/></svg>';

// Per-isolate advisory usage cache (plain numbers, never cross-request Promises).
const USAGE_CACHE = new Map<string, UsageEntry>();

// What paid.ts runs on (subscriptions), once it's all there: a deploy without Stripe's keys or the database serves the
// pages and nothing else.
function accounts(env: Env, ctx?: ExecutionContext): Paid | null {
	if (!env.DB || !env.STRIPE_SECRET_KEY || !env.STRIPE_WEBHOOK_SECRET || !env.STRIPE_PRODUCT) return null;
	return {
		store: d1Store(env.DB),
		site: env.PUBLIC_URL.replace(/\/$/, ""),
		stripeKey: env.STRIPE_SECRET_KEY,
		stripeWebhookSecret: env.STRIPE_WEBHOOK_SECRET,
		stripeProduct: env.STRIPE_PRODUCT,
		// storage is sold once there's a token that may make buckets, and the account they go in
		buckets: env.CLOUDFLARE_STORAGE_TOKEN && env.CLOUDFLARE_ACCOUNT ? { token: env.CLOUDFLARE_STORAGE_TOKEN, account: env.CLOUDFLARE_ACCOUNT } : undefined,
		// and some is free once there's a key to hash network addresses with
		addressKey: env.ADDRESS_KEY || undefined,
		fetch: (input, init) => fetch(input, init),
		now: () => Math.floor(Date.now() / 1000),
		usageCache: USAGE_CACHE,
		waitUntil: ctx ? (promise) => ctx.waitUntil(promise) : undefined,
	};
}

// Stateless token exchange and refresh for Omacloud's built-in Google Drive
// Desktop OAuth client. Google requires a client_secret alongside PKCE; keeping
// it on this Worker keeps it out of the public source tree while keeping Arch
// source builds reproducible. Nothing is stored or logged, and anyone using
// their own Google Cloud project (OMACLOUD_GDRIVE_CLIENT_ID) talks straight to
// Google without touching this endpoint.
const GOOGLE_TOKEN_URL = "https://oauth2.googleapis.com/token";

function loopbackRedirect(uri: string): boolean {
	try {
		const u = new URL(uri);
		const port = Number(u.port);
		return (
			u.protocol === "http:" &&
			(u.hostname === "127.0.0.1" || u.hostname === "[::1]") &&
			!u.username &&
			!u.password &&
			Number.isInteger(port) &&
			port >= 1 &&
			port <= 65535 &&
			u.pathname === "/gdrive" &&
			!u.search &&
			!u.hash
		);
	} catch {
		return false;
	}
}

export async function googleToken(req: Request, env: Env, fetcher: typeof fetch = fetch): Promise<Response> {
	if (!env.GOOGLE_DRIVE_CLIENT_ID || !env.GOOGLE_DRIVE_CLIENT_SECRET) {
		return new Response("Not found\n", { status: 404, headers: { "x-content-type-options": "nosniff" } });
	}
	const bad = (error: string, error_description: string) =>
		new Response(JSON.stringify({ error, error_description }), {
			status: 400,
			headers: { "content-type": "application/json", "cache-control": "no-store", "x-content-type-options": "nosniff" },
		});
	const contentLength = Number(req.headers.get("content-length") ?? 0);
	if (contentLength > 8192) return bad("invalid_request", "request body too large");
	const raw = await req.text();
	if (raw.length > 8192) return bad("invalid_request", "request body too large");
	const asked = new URLSearchParams(raw);
	if (asked.get("client_id") !== env.GOOGLE_DRIVE_CLIENT_ID) {
		return bad("invalid_client", "unknown client_id");
	}
	const grant = asked.get("grant_type") ?? "";
	const forward = new URLSearchParams({
		client_id: env.GOOGLE_DRIVE_CLIENT_ID,
		client_secret: env.GOOGLE_DRIVE_CLIENT_SECRET,
		grant_type: grant,
	});
	if (grant === "authorization_code") {
		const code = asked.get("code") ?? "";
		const redirect = asked.get("redirect_uri") ?? "";
		const verifier = asked.get("code_verifier") ?? "";
		if (!code || !verifier || !loopbackRedirect(redirect)) {
			return bad("invalid_request", "code, code_verifier and a loopback /gdrive redirect_uri are required");
		}
		forward.set("code", code);
		forward.set("redirect_uri", redirect);
		forward.set("code_verifier", verifier);
	} else if (grant === "refresh_token") {
		const refresh = asked.get("refresh_token") ?? "";
		if (!refresh) return bad("invalid_request", "refresh_token is required");
		forward.set("refresh_token", refresh);
	} else {
		return bad("unsupported_grant_type", "only authorization_code and refresh_token are supported");
	}
	let res: Response;
	try {
		res = await fetcher(GOOGLE_TOKEN_URL, {
			method: "POST",
			headers: { "content-type": "application/x-www-form-urlencoded" },
			body: forward.toString(),
		});
	} catch {
		return new Response(JSON.stringify({ error: "temporarily_unavailable", error_description: "Google did not answer" }), {
			status: 502,
			headers: { "content-type": "application/json", "cache-control": "no-store", "x-content-type-options": "nosniff" },
		});
	}
	return new Response(res.body, {
		status: res.status,
		headers: {
			"content-type": res.headers.get("content-type") ?? "application/json",
			"cache-control": "no-store",
			"x-content-type-options": "nosniff",
		},
	});
}

// Optional comma-separated list of account_hash values exempt from hosted MCP billing
// (set via Worker secret for operator/reviewer accounts; empty by default).
function parseAllowAccounts(raw?: string): Set<string> | undefined {
	if (!raw) return undefined;
	const entries = raw
		.split(",")
		.map((s) => s.trim().toLowerCase())
		.filter((s) => /^[0-9a-f]{64}$/.test(s));
	return entries.length ? new Set(entries) : undefined;
}

export default {
	async fetch(req, env, ctx?: ExecutionContext): Promise<Response> {
		const url = new URL(req.url);
		const canonicalOrigin = (env.PUBLIC_URL || "https://omacloud.computer").replace(/\/$/, "");
		if (url.hostname.toLowerCase() === `www.${new URL(canonicalOrigin).hostname.toLowerCase()}`) {
			return new Response(null, {
				status: 301,
				headers: {
					location: `${canonicalOrigin}${url.pathname}${url.search}`,
					"cache-control": "public, max-age=86400",
					"x-content-type-options": "nosniff",
				},
			});
		}
		if (url.pathname === "/google/token" && req.method === "POST") {
			return googleToken(req, env);
		}
		if (
			env.DB &&
			env.MCP_TOKEN_KEY &&
			(url.pathname === "/mcp" ||
				url.pathname === "/mcp/manage" ||
				url.pathname === "/mcp/.well-known/openid-configuration" ||
				url.pathname.startsWith("/oauth/") ||
				url.pathname.startsWith("/.well-known/oauth-") ||
				url.pathname === "/.well-known/openid-configuration" ||
				url.pathname === "/.well-known/openid-configuration/mcp")
		) {
			const mcpRes = await handleMcp(
				{
					store: d1McpStore(env.DB),
					site: env.PUBLIC_URL,
					tokenKey: env.MCP_TOKEN_KEY,
					paidApi: accounts(env, ctx),
					mcpAllowAccounts: parseAllowAccounts(env.MCP_ALLOW_ACCOUNTS),
					googleClientId: env.GOOGLE_DRIVE_CLIENT_ID,
					googleClientSecret: env.GOOGLE_DRIVE_CLIENT_SECRET,
					waitUntil: ctx ? (promise) => ctx.waitUntil(promise) : undefined,
				},
				req,
			);
			if (mcpRes) return mcpRes;
		}
		if (url.pathname.startsWith("/api/") || url.pathname.startsWith("/subscribe/")) {
			const tier = accounts(env, ctx);
			try {
				const answered = tier && (await paid(tier, req));
				if (answered) return answered;
			} catch (e) {
				// Stripe or Cloudflare said no: in their words, for the command to show
				return new Response(JSON.stringify({ error: { code: "unavailable", message: (e as Error).message } }), {
					status: 502,
					headers: { "content-type": "application/json", "cache-control": "no-store", "x-content-type-options": "nosniff" },
				});
			}
			return new Response("Not found\n", { status: 404, headers: { "x-content-type-options": "nosniff" } });
		}
		if (req.method === "GET" || req.method === "HEAD") {
			if (url.pathname === "/demo.mp4") return serveVideo(req, env);
			// the site is what it's for: installing Omacloud, opening a person's files, and what that page loads
			if (
				url.pathname === "/" ||
				url.pathname === "/manifest.json" ||
				url.pathname === "/overview.png" ||
				url.pathname === "/og-card.png" ||
				url.pathname.startsWith("/assets/") ||
				url.pathname === "/omacloud_web.wasm"
			) {
				return files(req, env, url);
			}
			// where the page was: a browser keeps a web link's # across the redirect;
			// always derive the target origin from PUBLIC_URL, never raw Host/X-Forwarded-Host.
			if (url.pathname === "/files" || url.pathname === "/files/") {
				const origin = (env.PUBLIC_URL || url.origin).replace(/\/$/, "");
				return new Response(null, {
					status: 301,
					headers: {
						location: `${origin}/${url.search}`,
						"cache-control": "public, max-age=86400",
						"x-content-type-options": "nosniff",
					},
				});
			}
			if (url.pathname === "/privacy") return secureDocument(pages.privacy(env));
			if (url.pathname === "/terms") return secureDocument(pages.terms(env));
			if (url.pathname === "/.well-known/openai-apps-challenge") {
				const token = env.OPENAI_APPS_CHALLENGE?.trim();
				if (!token) {
					return new Response("Not found\n", {
						status: 404,
						headers: { "cache-control": "no-store", "x-content-type-options": "nosniff" },
					});
				}
				return new Response(req.method === "HEAD" ? null : token, {
					status: 200,
					headers: {
						"content-type": "text/plain; charset=utf-8",
						"cache-control": "no-store",
						"x-content-type-options": "nosniff",
					},
				});
			}
			if (url.pathname === "/subscribed") return secureDocument(pages.subscribed(env));
			if (url.pathname === "/llms.txt") return pages.llms(env);
			if (url.pathname === "/health") {
				return new Response("ok", { headers: { "cache-control": "no-store", "x-content-type-options": "nosniff" } });
			}
			// for search engines: everything may be read, and where the pages are
			if (url.pathname === "/robots.txt") return pages.robots(env);
			if (url.pathname === "/sitemap.xml") return pages.sitemap(env);
			if (url.pathname === "/logo.svg") {
				return new Response(LOGO, {
					headers: {
						"content-type": "image/svg+xml",
						"cache-control": "public, max-age=86400, stale-while-revalidate=604800",
						"x-content-type-options": "nosniff",
					},
				});
			}
			// the latest release's installer: what it installs it checks
			// against the signing key it pins, wherever it came from
			if (url.pathname === "/install.sh") {
				return new Response(null, {
					status: 302,
					headers: {
						location: "https://github.com/ferdousbhai/omacloud/releases/latest/download/install.sh",
						"cache-control": "no-store",
						"x-content-type-options": "nosniff",
					},
				});
			}
		}
		return new Response("Not found\n", { status: 404, headers: { "x-content-type-options": "nosniff" } });
	},
	// the daily check of free storage (cloudflare.config.ts says when) and expired MCP rows
	async scheduled(_controller, env): Promise<void> {
		const now = Math.floor(Date.now() / 1000);
		const pruneMcp = env.DB && env.MCP_TOKEN_KEY ? (ts: number) => d1McpStore(env.DB).pruneExpired(ts) : undefined;
		const tier = accounts(env);
		if (tier) {
			await daily(pruneMcp ? { ...tier, pruneMcp } : tier);
		} else if (pruneMcp) {
			await pruneMcp(now);
		}
	},
} satisfies ExportedHandler<Env>;
