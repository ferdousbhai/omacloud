import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import worker, { googleToken } from "../src/index.ts";
import { filesCsp } from "../src/security-headers.ts";

// The assets as Cloudflare serves them: the browser page, one of its scripts,
// its WebAssembly, and what the build leaves beside them.
const assets = {
	fetch: async (req: Request) => {
		const path = new URL(req.url).pathname;
		if (path === "/") return new Response("<!doctype html>", { headers: { "content-type": "text/html; charset=utf-8" } });
		if (path === "/overview.png") return new Response("\x89PNG", { headers: { "content-type": "image/png" } });
		if (path === "/og-card.png") return new Response("\x89PNG", { headers: { "content-type": "image/png" } });
		if (path === "/demo.mp4") return new Response("0123456789", { headers: { "content-type": "video/mp4", "content-length": "10" } });
		if (path === "/manifest.json") return new Response('{"name":"Omacloud"}', { headers: { "content-type": "application/manifest+json" } });
		if (path === "/assets/app-abc123.js") return new Response("//", { headers: { "content-type": "text/javascript" } });
		if (path === "/omacloud_web.wasm") return new Response("\0asm", { headers: { "content-type": "application/wasm" } });
		if (path === "/style-hash.txt") return new Response("sha256-x", { headers: { "content-type": "text/plain" } });
		return new Response("Not found", { status: 404 });
	},
};
const env = { PUBLIC_URL: "https://omacloud.computer", ASSETS: assets } as unknown as Env;
const get = (path: string, method = "GET") =>
	worker.fetch(new Request(`https://omacloud.computer${path}`, { method }) as never, env);

test("the pages are served, and nothing else", async () => {
	for (const path of ["/privacy", "/terms", "/subscribed", "/llms.txt", "/health"]) assert.equal((await get(path)).status, 200, path);
	// search engines are told they may read it all, and where the pages are
	assert.match(await (await get("/robots.txt")).text(), /^User-agent: \*\nAllow: \/\n\nSitemap: https:\/\/omacloud\.computer\/sitemap\.xml\n$/);
	const sitemap = await (await get("/sitemap.xml")).text();
	for (const path of ["/", "/privacy", "/terms"]) assert.ok(sitemap.includes(`<loc>https://omacloud.computer${path}</loc>`), path);
	assert.ok(!sitemap.includes("/files"));
	// the page's old address sends to the site, as links and bookmarks to it
	// were given (a web link's # stays with the browser across it)
	for (const old of ["/files", "/files/"]) {
		const sent = await get(old);
		assert.equal(sent.status, 301, old);
		assert.equal(sent.headers.get("location"), "https://omacloud.computer/", old);
	}
	assert.equal((await get("/files/?from=x")).headers.get("location"), "https://omacloud.computer/?from=x");
	// nothing is kept for anyone until Stripe's keys and the database are there
	assert.equal((await get("/api/subscription")).status, 404);
	assert.equal((await get(`/subscribe/${"a".repeat(64)}`)).status, 404);
	for (const gone of ["/signin", "/s", "/connector/worker.js", "/cloudflare/callback?code=abc&state=43121.xyz"]) assert.equal((await get(gone)).status, 404, gone);
	assert.equal((await get("/", "POST")).status, 404);
});

test("the HTML pages, and only they, carry the security headers", async () => {
	for (const path of ["/privacy", "/terms"]) {
		const r = await get(path);
		assert.equal(r.headers.get("x-frame-options"), "DENY", path);
		assert.equal(r.headers.get("referrer-policy"), "no-referrer", path);
		assert.equal(r.headers.get("permissions-policy"), "camera=(), microphone=(), geolocation=()", path);
		assert.match(r.headers.get("content-security-policy") ?? "", /frame-ancestors 'none'/, path);
	}
	for (const path of ["/llms.txt", "/health", "/robots.txt", "/sitemap.xml"]) {
		const r = await get(path);
		assert.equal(r.headers.get("x-frame-options"), null, path);
		assert.equal(r.headers.get("x-content-type-options"), "nosniff", path);
	}
});

test("cached redirects and public pages ignore spoofed Host and X-Forwarded headers", async () => {
	const spoof = (path: string) =>
		worker.fetch(
			new Request(`https://evil.example${path}`, {
				headers: {
					"x-forwarded-host": "attacker.example",
					"x-forwarded-proto": "http",
				},
			}) as never,
			env,
		);
	const redir = await spoof("/files/?a=1");
	assert.equal(redir.status, 301);
	assert.equal(redir.headers.get("location"), "https://omacloud.computer/?a=1");
	assert.equal(redir.headers.get("x-content-type-options"), "nosniff");
	assert.equal(redir.headers.get("cache-control"), "public, max-age=86400");

	const wwwRedir = await worker.fetch(
		new Request("https://www.omacloud.computer/privacy?a=1", {
			headers: { "x-forwarded-host": "attacker.example", "x-forwarded-proto": "http" },
		}) as never,
		env,
	);
	assert.equal(wwwRedir.status, 301);
	assert.equal(wwwRedir.headers.get("location"), "https://omacloud.computer/privacy?a=1");
	assert.equal(wwwRedir.headers.get("cache-control"), "public, max-age=86400");
	assert.equal(wwwRedir.headers.get("x-content-type-options"), "nosniff");

	for (const path of ["/privacy", "/robots.txt", "/sitemap.xml", "/llms.txt"]) {
		const body = await (await spoof(path)).text();
		assert.ok(!body.includes("evil.example") && !body.includes("attacker.example"), path);
		assert.ok(body.includes("https://omacloud.computer"), path);
	}
});

test("/install.sh sends to the latest release's installer", async () => {
	const r = await get("/install.sh");
	assert.equal(r.status, 302);
	assert.equal(r.headers.get("location"), "https://github.com/ferdousbhai/omacloud/releases/latest/download/install.sh");
});

test("Omacloud in a browser is served under a policy that loads only this site's code", async () => {
	const page = await get("/");
	assert.equal(page.status, 200);
	const csp = page.headers.get("content-security-policy") ?? "";
	for (const part of ["default-src 'none'", "script-src 'self' 'wasm-unsafe-eval'", "worker-src 'self'", "media-src 'self' blob:", "manifest-src 'self'", "connect-src 'self' https:", "frame-ancestors 'none'"]) {
		assert.ok(csp.includes(part), part);
	}
	assert.doesNotMatch(csp, /'unsafe-inline'|'unsafe-eval'|\*/);
	// the one policy: a second in the page itself would be enforced too, and the two drift
	assert.doesNotMatch(readFileSync(new URL("../../web/index.html", import.meta.url).pathname, "utf8"), /http-equiv="Content-Security-Policy"/i);
	assert.equal(page.headers.get("x-frame-options"), "DENY");
	assert.equal(page.headers.get("cache-control"), "no-cache");
	// hashed chunks and versioned WASM are cached immutably; unversioned WASM is not
	const hashed = await get("/assets/app-abc123.js");
	assert.equal(hashed.status, 200);
	assert.equal(hashed.headers.get("x-content-type-options"), "nosniff");
	assert.equal(hashed.headers.get("cache-control"), "public, max-age=31536000, immutable");
	const versionedWasm = await get("/omacloud_web.wasm?v=deadbeef");
	assert.equal(versionedWasm.headers.get("cache-control"), "public, max-age=31536000, immutable");
	const bareWasm = await get("/omacloud_web.wasm");
	assert.equal(bareWasm.headers.get("cache-control"), null);
	const shot = await get("/overview.png");
	assert.equal(shot.status, 200);
	assert.equal(shot.headers.get("x-content-type-options"), "nosniff");
	assert.equal(shot.headers.get("cache-control"), "public, max-age=3600, stale-while-revalidate=86400");
	const ogCard = await get("/og-card.png");
	assert.equal(ogCard.status, 200);
	assert.equal(ogCard.headers.get("x-content-type-options"), "nosniff");
	assert.equal(ogCard.headers.get("cache-control"), "public, max-age=3600, stale-while-revalidate=86400");
	const manifest = await get("/manifest.json");
	assert.equal(manifest.status, 200);
	assert.equal(manifest.headers.get("x-content-type-options"), "nosniff");
	assert.equal(manifest.headers.get("cache-control"), "public, max-age=3600, stale-while-revalidate=86400");
	// /demo.mp4 supports Safari byte ranges (206 Partial Content + 416)
	const fullVideo = await get("/demo.mp4");
	assert.equal(fullVideo.status, 200);
	assert.equal(fullVideo.headers.get("accept-ranges"), "bytes");
	assert.equal(fullVideo.headers.get("x-content-type-options"), "nosniff");
	const rangeVideo = await worker.fetch(
		new Request("https://omacloud.computer/demo.mp4", { headers: { Range: "bytes=2-5" } }) as never,
		env,
	);
	assert.equal(rangeVideo.status, 206);
	assert.equal(rangeVideo.headers.get("content-range"), "bytes 2-5/10");
	assert.equal(await rangeVideo.text(), "2345");
	const badRange = await worker.fetch(
		new Request("https://omacloud.computer/demo.mp4", { headers: { Range: "bytes=20-25" } }) as never,
		env,
	);
	assert.equal(badRange.status, 416);
	// style hash pins only valid sha256 values, never 'unsafe-inline'
	const hashedCsp = filesCsp("sha256-AbCdEf012345+/=");
	assert.ok(hashedCsp.includes("style-src 'self' 'sha256-AbCdEf012345+/='"));
	assert.doesNotMatch(hashedCsp, /'unsafe-inline'/);
	assert.equal(filesCsp("'unsafe-inline'"), filesCsp());
	assert.equal((await get("/assets/nothing.js")).status, 404);
	// only the page and what it loads come from the assets
	for (const other of ["/style-hash.txt", "/files/app.js", "/filesystem"]) assert.equal((await get(other)).status, 404, other);
});

test("the logo and the health check carry their own headers", async () => {
	assert.match((await get("/logo.svg")).headers.get("content-type") ?? "", /svg/);
	assert.equal((await get("/logo.svg")).headers.get("x-content-type-options"), "nosniff");
	assert.equal((await get("/health")).headers.get("cache-control"), "no-store");
});

test("Google Drive token proxy injects client_secret only for Omacloud's client and loopback PKCE", async () => {
	// disabled when the secret isn't configured
	const off = await worker.fetch(new Request("https://omacloud.computer/google/token", { method: "POST", body: "" }) as never, env);
	assert.equal(off.status, 404);

	const gEnv = {
		...env,
		GOOGLE_DRIVE_CLIENT_ID: "cid.apps.googleusercontent.com",
		GOOGLE_DRIVE_CLIENT_SECRET: "secret-only-on-worker",
	} as unknown as Env;
	const seen: URLSearchParams[] = [];
	const fakeFetch = (async (_url: string | URL | Request, init?: RequestInit) => {
		seen.push(new URLSearchParams(String(init?.body ?? "")));
		return new Response(JSON.stringify({ access_token: "ya29.ok", expires_in: 3600 }), {
			status: 200,
			headers: { "content-type": "application/json" },
		});
	}) as typeof fetch;
	const post = (body: Record<string, string>) =>
		googleToken(
			new Request("https://omacloud.computer/google/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams(body).toString(),
			}),
			gEnv,
			fakeFetch,
		);

	// rejects wrong client_id, bad grant_type, missing PKCE verifier, non-loopback redirect, or oversized body
	const huge = await googleToken(
		new Request("https://omacloud.computer/google/token", {
			method: "POST",
			headers: { "content-type": "application/x-www-form-urlencoded" },
			body: "x".repeat(9000),
		}),
		gEnv,
		fakeFetch,
	);
	assert.equal(huge.status, 400);
	assert.equal((await post({ client_id: "other", grant_type: "refresh_token", refresh_token: "r" })).status, 400);
	assert.equal((await post({ client_id: "cid.apps.googleusercontent.com", grant_type: "client_credentials" })).status, 400);
	assert.equal(
		(
			await post({
				client_id: "cid.apps.googleusercontent.com",
				grant_type: "authorization_code",
				code: "c",
				redirect_uri: "https://evil.example/gdrive",
				code_verifier: "v",
			})
		).status,
		400,
	);
	assert.equal(
		(
			await post({
				client_id: "cid.apps.googleusercontent.com",
				grant_type: "authorization_code",
				code: "c",
				redirect_uri: "http://127.0.0.1:43210/gdrive",
			})
		).status,
		400,
	);
	assert.equal(seen.length, 0);

	// forwards valid PKCE code exchange and refresh_token with client_secret injected
	const r1 = await post({
		client_id: "cid.apps.googleusercontent.com",
		grant_type: "authorization_code",
		code: "code-1",
		redirect_uri: "http://127.0.0.1:43210/gdrive",
		code_verifier: "verifier-1",
	});
	assert.equal(r1.status, 200);
	assert.equal(r1.headers.get("cache-control"), "no-store");
	assert.equal(seen[0].get("client_secret"), "secret-only-on-worker");
	assert.equal(seen[0].get("code"), "code-1");
	assert.equal(seen[0].get("code_verifier"), "verifier-1");

	const r2 = await post({
		client_id: "cid.apps.googleusercontent.com",
		grant_type: "refresh_token",
		refresh_token: "rt-1",
	});
	assert.equal(r2.status, 200);
	assert.equal(seen[1].get("client_secret"), "secret-only-on-worker");
	assert.equal(seen[1].get("refresh_token"), "rt-1");
});

test("the daily check of free storage runs once a day, on the site's database", async () => {
	const { default: config } = await import("../cloudflare.config.ts");
	const schedules = (config as unknown as { worker: { triggers: { schedule: string }[] } }).worker.triggers.map((t) => t.schedule);
	assert.equal(schedules.length, 1);
	assert.match(schedules[0], /^\d+ \d+ \* \* \*$/);
	// it forgets the free accounts each network set up more than a day ago, and prunes expired MCP rows
	const ran: string[] = [];
	const db = {
		batch: async (stmts: Array<{ sql?: string }>) => {
			for (const s of stmts) if (s?.sql) ran.push(s.sql);
			return [];
		},
		prepare: (sql: string) => ({
			sql,
			run: async () => ({}),
			bind: () => ({
				sql,
				run: async () => void ran.push(sql),
				all: async () => ({ results: [] }),
				first: async () => null,
			}),
		}),
	};
	const site = { ...env, DB: db, STRIPE_SECRET_KEY: "sk", STRIPE_WEBHOOK_SECRET: "whsec", STRIPE_PRODUCT: "prod", MCP_TOKEN_KEY: "k".repeat(32) } as unknown as Env;
	await worker.scheduled({} as never, site);
	assert.ok(ran.some((q) => q.startsWith("DELETE FROM free_given")), ran.join("\n"));
	assert.ok(ran.some((q) => q.startsWith("DELETE FROM mcp_codes")), ran.join("\n"));
	assert.ok(ran.some((q) => q.startsWith("DELETE FROM mcp_pairings")), ran.join("\n"));

	// Self-hosted MCP without Stripe still prunes expired MCP codes and pairings in scheduled()
	ran.length = 0;
	const mcpOnly = { ...env, DB: db, MCP_TOKEN_KEY: "k".repeat(32) } as unknown as Env;
	await worker.scheduled({} as never, mcpOnly);
	assert.ok(ran.some((q) => q.startsWith("DELETE FROM mcp_codes")), ran.join("\n"));
	assert.ok(ran.some((q) => q.startsWith("DELETE FROM mcp_pairings")), ran.join("\n"));
});

test("static assets bypass the Worker with _headers and 404-page while dynamic routes, / and /demo.mp4 run the Worker first", async () => {
	const { default: config } = await import("../cloudflare.config.ts");
	const assetsCfg = (config as unknown as { worker: { assets?: { notFoundHandling?: string; runWorkerFirst?: boolean | string[] } } }).worker.assets;
	assert.equal(assetsCfg?.notFoundHandling, "404-page");
	assert.ok(Array.isArray(assetsCfg?.runWorkerFirst), "runWorkerFirst must be an explicit route list");
	const routes = new Set(assetsCfg.runWorkerFirst);
	for (const dynamic of ["/", "/demo.mp4", "/api/*", "/subscribe/*", "/mcp", "/mcp/*", "/oauth/*", "/.well-known/*", "/google/token", "/health", "/privacy", "/terms"]) {
		assert.ok(routes.has(dynamic), `missing dynamic route ${dynamic}`);
	}
	for (const staticPath of ["/assets/*", "/omacloud_web.wasm", "/og-card.png", "/overview.png", "/manifest.json"]) {
		assert.ok(!routes.has(staticPath), `static asset ${staticPath} must not invoke Worker`);
	}
	const headersFile = readFileSync(new URL("../static/_headers", import.meta.url).pathname, "utf8");
	assert.match(headersFile, /\/\*\n\s+X-Content-Type-Options: nosniff/);
	assert.match(headersFile, /\/assets\/\*\n\s+Cache-Control: public, max-age=31536000, immutable/);
	assert.match(headersFile, /\/omacloud_web\.wasm\n\s+Cache-Control: public, max-age=31536000, immutable/);
	for (const p of ["/og-card.png", "/overview.png", "/manifest.json"]) {
		assert.ok(headersFile.includes(`${p}\n  Cache-Control: public, max-age=3600, stale-while-revalidate=86400`), p);
	}
	const notFoundPage = readFileSync(new URL("../static/404.html", import.meta.url).pathname, "utf8");
	assert.match(notFoundPage, /Not found/);
});
