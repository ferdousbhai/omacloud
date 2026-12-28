import assert from "node:assert/strict";
import { test } from "node:test";

import {
	MCP_FREE_PREVIEW_CALLS,
	type McpClientRow,
	type McpCodeRow,
	type McpDeps,
	type McpPairingRow,
	type McpStore,
	type McpTokenRow,
	allowedResourceParam,
	handleMcp,
	normalizePairCode,
	redirectUriMatches,
} from "../src/mcp.ts";
import { RefusedError, type WasmReader, accountIdentityHash, isPublicHttpsUrl, normalizePath, resolveUserCredential } from "../src/mcp-vault.ts";
import type { Paid, Storage, Store, Subscriber } from "../src/paid.ts";

function memoryMcpStore(): {
	store: McpStore;
	clients: Map<string, McpClientRow>;
	codes: Map<string, McpCodeRow>;
	tokens: Map<string, McpTokenRow>;
	pairings: Map<string, McpPairingRow>;
} {
	const clients = new Map<string, McpClientRow>();
	const codes = new Map<string, McpCodeRow>();
	const tokens = new Map<string, McpTokenRow>();
	const pairings = new Map<string, McpPairingRow>();
	const previewCalls = new Map<string, number>();
	const store: McpStore = {
		async getClient(id) {
			return clients.get(id) ?? null;
		},
		async putClient(row) {
			clients.set(row.client_id, { ...row });
		},
		async putCode(row) {
			codes.set(row.id, { ...row });
		},
		async takeCode(id) {
			const row = codes.get(id) ?? null;
			codes.delete(id);
			return row;
		},
		async putToken(row) {
			tokens.set(row.id, { ...row });
		},
		async getToken(id) {
			return tokens.get(id) ?? null;
		},
		async touchToken(id, now) {
			const row = tokens.get(id);
			if (row && !row.revoked) row.last_used_at = now;
		},
		async revokeToken(id) {
			const row = tokens.get(id);
			if (!row || row.revoked) return false;
			row.revoked = 1;
			row.server_half = "";
			return true;
		},
		async listTokensByAccount(accountHash) {
			return [...tokens.values()].filter((r) => r.account_hash === accountHash && !r.revoked);
		},
		async revokeAllByAccount(accountHash) {
			let n = 0;
			for (const row of tokens.values()) {
				if (row.account_hash === accountHash && !row.revoked) {
					row.revoked = 1;
					row.server_half = "";
					n++;
				}
			}
			return n;
		},
		async putPairing(row, now) {
			for (const [k, v] of pairings) {
				if (v.expires_at < now) pairings.delete(k);
			}
			pairings.set(row.id, { ...row });
		},
		async getPairing(id) {
			return pairings.get(id) ?? null;
		},
		async updatePairingPrefs(id, folders, readOnly) {
			const row = pairings.get(id);
			if (!row || row.status !== "pending") return false;
			row.folders = folders;
			row.read_only = readOnly;
			return true;
		},
		async completePairing(id, wrappedResult) {
			const row = pairings.get(id);
			if (!row || row.status !== "pending") return false;
			row.status = "ready";
			row.wrapped_result = wrappedResult;
			return true;
		},
		async takeReadyPairing(id) {
			const row = pairings.get(id);
			if (!row || row.status !== "ready") return null;
			pairings.delete(id);
			return row;
		},
		async getPreviewCalls(accountHash) {
			return previewCalls.get(accountHash) ?? 0;
		},
		async consumePreviewCall(accountHash, limit) {
			const current = previewCalls.get(accountHash) ?? 0;
			if (current >= limit) return { allowed: false, used: current };
			const next = current + 1;
			previewCalls.set(accountHash, next);
			return { allowed: true, used: next };
		},
	};
	return { store, clients, codes, tokens, pairings };
}

async function pkcePair(): Promise<{ verifier: string; challenge: string }> {
	const verifier = "v".repeat(48);
	const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
	const challenge = btoa(String.fromCharCode(...new Uint8Array(digest)))
		.replace(/\+/g, "-")
		.replace(/\//g, "_")
		.replace(/=+$/, "");
	return { verifier, challenge };
}

function fakeReaderFactory(files: Record<string, string>, deletedFile?: { path: string; content: string }): () => Promise<WasmReader> {
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const blobs = new Map<string, Uint8Array>();

	const putBlob = (id: string, data: Uint8Array) => {
		blobs.set(id, data);
	};

	// Build two snapshots: snap-old (with optional deleted file + v1) and snap-new (current files)
	const docsChildrenNew: Array<Record<string, unknown>> = [];
	const docsChildrenOld: Array<Record<string, unknown>> = [];
	for (const [name, text] of Object.entries(files)) {
		const idNew = `blob-new-${name}`;
		putBlob(idNew, enc.encode(text));
		docsChildrenNew.push({ name, type: "file", size: text.length, mtime: "2026-12-18T10:00:00Z", content: [idNew] });
		const idOld = `blob-old-${name}`;
		const oldText = `${text}\n(v1)`;
		putBlob(idOld, enc.encode(oldText));
		docsChildrenOld.push({ name, type: "file", size: oldText.length, mtime: "2026-12-17T10:00:00Z", content: [idOld] });
	}
	if (deletedFile) {
		const idDel = "blob-deleted";
		putBlob(idDel, enc.encode(deletedFile.content));
		docsChildrenOld.push({
			name: deletedFile.path.split("/").pop(),
			type: "file",
			size: deletedFile.content.length,
			mtime: "2026-12-16T10:00:00Z",
			content: [idDel],
		});
	}

	putBlob("tree-docs-new", enc.encode(JSON.stringify({ nodes: docsChildrenNew })));
	putBlob("tree-docs-old", enc.encode(JSON.stringify({ nodes: docsChildrenOld })));
	putBlob("tree-work", enc.encode(JSON.stringify({ nodes: [{ name: "secret.txt", type: "file", size: 6, mtime: "2026-12-18T10:00:00Z", content: ["blob-work"] }] })));
	putBlob("blob-work", enc.encode("secret"));
	putBlob(
		"tree-root-new",
		enc.encode(
			JSON.stringify({
				nodes: [
					{ name: "Documents", type: "dir", subtree: "tree-docs-new" },
					{ name: "Work", type: "dir", subtree: "tree-work" },
					{ name: ".omacloud", type: "dir", subtree: "tree-work" },
				],
			}),
		),
	);
	putBlob(
		"tree-root-old",
		enc.encode(
			JSON.stringify({
				nodes: [
					{ name: "Documents", type: "dir", subtree: "tree-docs-old" },
					{ name: "Work", type: "dir", subtree: "tree-work" },
				],
			}),
		),
	);

	return async () => ({
		open() {},
		openKey() {},
		file(stored) {
			return JSON.parse(dec.decode(stored));
		},
		addIndex() {
			return 1;
		},
		locate(id) {
			const b = blobs.get(id);
			if (!b) throw new Error(`missing blob ${id}`);
			return { pack: `pack_${id}`, offset: 0, length: b.byteLength };
		},
		blob(id, stored) {
			return blobs.get(id) ?? stored;
		},
		blobs(items, packBytes) {
			return items.map(({ id, offset, length }) => blobs.get(id) ?? packBytes.subarray(offset, offset + length));
		},
		unseal(_seed, sealed) {
			return JSON.parse(dec.decode(sealed));
		},
		upload(_seed, _endorsement, path, _mtime, _nonce, content) {
			return enc.encode(JSON.stringify({ kind: "upload", path, bytes: content.byteLength }));
		},
		action(_seed, _endorsement, op, path, to) {
			return enc.encode(JSON.stringify({ kind: "action", op, path, to }));
		},
		recoveryRoot() {
			return "a".repeat(64);
		},
		recoveryOpen() {
			return "{}";
		},
	});
}

function makeFakeS3Fetch(puts: Array<{ key: string; body: string }>): typeof fetch {
	const enc = new TextEncoder();
	const listXml = (keys: string[]) =>
		`<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key><LastModified>2026-12-18T10:00:00Z</LastModified></Contents>`).join("")}</ListBucketResult>`;
	return (async (input: string | URL | Request, init?: RequestInit) => {
		const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
		const method = init?.method ?? "GET";
		if (method === "PUT") {
			const key = url.pathname.replace(/^\/[^/]+\//, "");
			const raw = init?.body instanceof Uint8Array ? new TextDecoder().decode(init.body) : String(init?.body ?? "");
			puts.push({ key, body: raw });
			return new Response("", { status: 200 });
		}
		if (url.searchParams.get("list-type") === "2") {
			const prefix = url.searchParams.get("prefix") ?? "";
			if (prefix === "omacloud-coordination/heads/") return new Response(listXml(["omacloud-coordination/heads/2.json"]), { status: 200 });
			if (prefix === "snapshots/") return new Response(listXml(["snapshots/snap-new", "snapshots/snap-old"]), { status: 200 });
			if (prefix === "index/") return new Response(listXml(["index/idx1"]), { status: 200 });
			return new Response(listXml([]), { status: 200 });
		}
		const key = url.pathname.replace(/^\/[^/]+\//, "");
		if (key === "omacloud-coordination/heads/2.json") {
			return new Response(JSON.stringify({ snapshot: "snap-new" }), { status: 200 });
		}
		if (key === "snapshots/snap-new") {
			return new Response(JSON.stringify({ time: "2026-12-18T10:00:00Z", tree: "tree-root-new", hostname: "omarchy-laptop" }), { status: 200 });
		}
		if (key === "snapshots/snap-old") {
			return new Response(JSON.stringify({ time: "2026-12-17T10:00:00Z", tree: "tree-root-old", hostname: "omarchy-laptop" }), { status: 200 });
		}
		return new Response(enc.encode("ok"), { status: 200 });
	}) as typeof fetch;
}

function makeWebCode(withWrite: boolean): string {
	const seed = new Uint8Array(32).fill(7);
	const seedB64 = btoa(String.fromCharCode(...seed)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
	const payload: Record<string, unknown> = {
		v: 2,
		endpoint: "https://acct.r2.cloudflarestorage.com",
		bucket: "test-bucket",
		root: "",
		region: "auto",
		key: "AKIA_TEST_KEY",
		secret: "SUPER_SECRET_BUCKET_KEY",
		master: { encrypt: "MASTER_ENC_KEY_SECRET", mac: { k: "k", r: "r" } },
	};
	if (withWrite) {
		payload.upload = {
			inbox: "omacloud-inbox",
			seed: seedB64,
			endorsement: { key: "pub", until: 2_000_000_000, device: "dev", sig: "sig" },
		};
	}
	const b64 = btoa(JSON.stringify(payload)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
	return `omacloud-web-${b64}`;
}

test("SSRF and path sandboxing guards reject private endpoints, hidden files, and traversal", () => {
	assert.equal(isPublicHttpsUrl("https://acct.r2.cloudflarestorage.com")?.origin, "https://acct.r2.cloudflarestorage.com");
	for (const bad of [
		"http://acct.r2.cloudflarestorage.com",
		"https://127.0.0.1/x",
		"https://localhost/x",
		"https://169.254.169.254/latest",
		"https://10.0.0.1/bucket",
		"https://[::1]/bucket",
		"https://metadata.google.internal/x",
		"https://user:pass@example.com/x",
	]) {
		assert.equal(isPublicHttpsUrl(bad), null, bad);
	}
	assert.equal(normalizePath("/Documents/Notes/a.md/"), "Documents/Notes/a.md");
	for (const bad of ["../etc/passwd", "Documents/../Work/a", ".omacloud/settings", "Documents/.secret", "a\\b"]) {
		assert.throws(() => normalizePath(bad), /not allowed/);
	}
	assert.throws(() => normalizePath("Documents", { requireInsideFolder: true }), /inside a synced folder/);
});

test("OAuth 2.1 split-key flow keeps zero vault secrets in D1 and executes remote R2 MCP tools + revocation", async () => {
	const origFetch = globalThis.fetch;
	const puts: Array<{ key: string; body: string }> = [];
	globalThis.fetch = makeFakeS3Fetch(puts);
	try {
		const { store, codes, tokens } = memoryMcpStore();
		const now = 1_800_000_000;
		const deps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-worker-mcp-token-secret-32bytes!",
			createReader: fakeReaderFactory({ "bali-trip.md": "# Bali\nFlight SQ938 on Dec 22\n" }, { path: "Documents/old-note.md", content: "gone" }),
			now: () => now,
		};

		// 1. Discovery + unauthenticated 401 challenge
		const prm = await handleMcp(deps, new Request("https://omacloud.computer/.well-known/oauth-protected-resource"));
		assert.equal(prm?.status, 200);
		assert.equal(((await prm!.json()) as { resource: string }).resource, "https://omacloud.computer/mcp");

		const unauth = await handleMcp(deps, new Request("https://omacloud.computer/mcp", { method: "POST", body: "{}" }));
		assert.equal(unauth?.status, 401);
		assert.match(unauth!.headers.get("www-authenticate") ?? "", /oauth-protected-resource/);

		// 2. Dynamic Client Registration
		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({
					client_name: "Gemini Mobile",
					redirect_uris: ["https://gemini.google.com/oauth/callback"],
					token_endpoint_auth_method: "none",
				}),
			}),
		);
		assert.equal(regRes?.status, 201);
		const reg = (await regRes!.json()) as { client_id: string };

		// 3. GET /oauth/authorize consent page -> extract CSRF
		const { verifier, challenge } = await pkcePair();
		const authUrl = new URL("https://omacloud.computer/oauth/authorize");
		authUrl.searchParams.set("client_id", reg.client_id);
		authUrl.searchParams.set("redirect_uri", "https://gemini.google.com/oauth/callback");
		authUrl.searchParams.set("response_type", "code");
		authUrl.searchParams.set("state", "xyz");
		authUrl.searchParams.set("code_challenge", challenge);
		authUrl.searchParams.set("code_challenge_method", "S256");

		const getConsent = await handleMcp(deps, new Request(authUrl));
		assert.equal(getConsent?.status, 200);
		const html = await getConsent!.text();
		const csrf = html.match(/name="csrf" value="([^"]+)"/)?.[1];
		assert.ok(csrf, "consent page includes CSRF token");

		// 4. POST /oauth/authorize with read+write web code scoped to Documents only
		const postConsent = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/authorize", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					client_id: reg.client_id,
					redirect_uri: "https://gemini.google.com/oauth/callback",
					response_type: "code",
					state: "xyz",
					code_challenge: challenge,
					code_challenge_method: "S256",
					scope: "omacloud",
					csrf,
					decision: "allow",
					credential: makeWebCode(true),
					folders: "Documents",
				}).toString(),
			}),
		);
		assert.equal(postConsent?.status, 302);
		const loc = new URL(postConsent!.headers.get("location") ?? "");
		assert.equal(loc.searchParams.get("state"), "xyz");
		const authCode = loc.searchParams.get("code") ?? "";
		assert.ok(authCode.startsWith("omc_cd_"));

		// Verify ZERO vault secrets were written to D1 mcp_codes!
		const codesDump = JSON.stringify([...codes.values()]);
		for (const secret of ["SUPER_SECRET_BUCKET_KEY", "MASTER_ENC_KEY_SECRET", "AKIA_TEST_KEY"]) {
			assert.ok(!codesDump.includes(secret), `D1 codes must never contain ${secret}`);
		}

		// 5. Exchange code with PKCE verifier
		const tokRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "authorization_code",
					code: authCode,
					redirect_uri: "https://gemini.google.com/oauth/callback",
					client_id: reg.client_id,
					code_verifier: verifier,
				}).toString(),
			}),
		);
		assert.equal(tokRes?.status, 200);
		const tok = (await tokRes!.json()) as { access_token: string; refresh_token: string };
		assert.ok(tok.access_token.startsWith("omc_at_"));
		assert.ok(tok.refresh_token.startsWith("omc_rt_"));

		// Verify ZERO vault secrets were written to D1 mcp_tokens!
		const tokensDump = JSON.stringify([...tokens.values()]);
		for (const secret of ["SUPER_SECRET_BUCKET_KEY", "MASTER_ENC_KEY_SECRET", "AKIA_TEST_KEY"]) {
			assert.ok(!tokensDump.includes(secret), `D1 tokens must never contain ${secret}`);
		}

		// Replaying the single-use auth code must fail.
		const replay = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "authorization_code",
					code: authCode,
					client_id: reg.client_id,
					code_verifier: verifier,
				}).toString(),
			}),
		);
		assert.equal(replay?.status, 400);

		const callMcp = async (accessToken: string, method: string, params: Record<string, unknown> = {}) => {
			const res = await handleMcp(
				deps,
				new Request("https://omacloud.computer/mcp", {
					method: "POST",
					headers: { "content-type": "application/json", authorization: `Bearer ${accessToken}` },
					body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
				}),
			);
			return { status: res?.status ?? 0, body: (await res!.json()) as Record<string, unknown> };
		};

		// 6. tools/list exposes all 6 consolidated tools with annotations
		const listedTools = await callMcp(tok.access_token, "tools/list");
		assert.equal(listedTools.status, 200);
		const toolNames = ((listedTools.body.result as { tools: Array<{ name: string }> }).tools ?? []).map((t) => t.name);
		assert.deepEqual(toolNames, [
			"list_files",
			"read_file",
			"search_files",
			"file_history",
			"write_file",
			"manage_files",
		]);

		// 7. Folder allowlist enforcement: root list_files includes status + Documents, hides Work
		const rootList = await callMcp(tok.access_token, "tools/call", { name: "list_files", arguments: { path: "" } });
		const rootText = ((rootList.body.result as { content: Array<{ text: string }> }).content[0]).text;
		assert.match(rootText, /Documents/);
		assert.match(rootText, /synced_at/);
		assert.doesNotMatch(rootText, /Work/);

		const blocked = await callMcp(tok.access_token, "tools/call", { name: "read_file", arguments: { path: "Work/secret.txt" } });
		assert.equal((blocked.body.result as { isError: boolean }).isError, true);

		// 8. read_file, search_files, file_history (versions + recently deleted)
		const read = await callMcp(tok.access_token, "tools/call", { name: "read_file", arguments: { path: "Documents/bali-trip.md" } });
		assert.match(((read.body.result as { content: Array<{ text: string }> }).content[0]).text, /SQ938/);

		const search = await callMcp(tok.access_token, "tools/call", { name: "search_files", arguments: { query: "SQ938" } });
		assert.match(((search.body.result as { content: Array<{ text: string }> }).content[0]).text, /bali-trip\.md/);

		const vers = await callMcp(tok.access_token, "tools/call", { name: "file_history", arguments: { path: "Documents/bali-trip.md" } });
		assert.equal((JSON.parse(((vers.body.result as { content: Array<{ text: string }> }).content[0]).text) as unknown[]).length, 2);

		const del = await callMcp(tok.access_token, "tools/call", { name: "file_history", arguments: { days: 30 } });
		assert.match(((del.body.result as { content: Array<{ text: string }> }).content[0]).text, /old-note\.md/);

		// 9. write_file & manage_files (restore) queue signed inbox items and bump changed markers
		const wr = await callMcp(tok.access_token, "tools/call", {
			name: "write_file",
			arguments: { path: "Documents/from-phone.md", content: "hello from Gemini\n" },
		});
		assert.equal((wr.body.result as { isError: boolean }).isError, false);
		const rst = await callMcp(tok.access_token, "tools/call", {
			name: "manage_files",
			arguments: { op: "restore", path: "Documents/bali-trip.md", version: 1 },
		});
		assert.equal((rst.body.result as { isError: boolean }).isError, false);
		assert.ok(puts.some((p) => p.key.startsWith("omacloud-inbox/") && p.key !== "omacloud-inbox/changed"));
		assert.ok(puts.some((p) => p.key === "omacloud-inbox/changed"));

		// 10. Refresh token rotates and revokes old access token
		const refRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "refresh_token",
					refresh_token: tok.refresh_token,
					client_id: reg.client_id,
				}).toString(),
			}),
		);
		assert.equal(refRes?.status, 200);
		const tok2 = (await refRes!.json()) as { access_token: string };
		assert.notEqual(tok2.access_token, tok.access_token);
		assert.equal((await callMcp(tok.access_token, "ping")).status, 401);
		assert.equal((await callMcp(tok2.access_token, "ping")).status, 200);

		// 11. RFC 7009 Revocation immediately invalidates the rotated token and wipes server_half
		const revRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/revoke", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({ token: tok2.access_token }).toString(),
			}),
		);
		assert.equal(revRes?.status, 200);
		assert.equal((await callMcp(tok2.access_token, "ping")).status, 401);
		for (const row of tokens.values()) assert.equal(row.server_half, "");
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("Short-code pairing approves OAuth and /mcp/manage without storing vault secrets or raw codes in D1", async () => {
	assert.equal(normalizePairCode("k7m4-p9x2"), "K7M4P9X2");
	assert.equal(normalizePairCode(" K7M4 P9X2 "), "K7M4P9X2");
	assert.equal(normalizePairCode("0000-1111"), null);
	assert.equal(normalizePairCode("SHORT"), null);

	const origFetch = globalThis.fetch;
	const puts: Array<{ key: string; body: string }> = [];
	globalThis.fetch = makeFakeS3Fetch(puts);
	try {
		const { store, pairings, codes, tokens } = memoryMcpStore();
		const now = 1_800_000_000;
		const deps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-master-token-key-at-least-32-bytes-long",
			createReader: fakeReaderFactory({ "trip.md": "Flight SQ938\n" }),
			now: () => now,
		};

		// 1. Register client and load /oauth/authorize -> receives 8-char pair code + browser poll token
		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ client_name: "Claude", redirect_uris: ["https://claude.ai/api/mcp/auth_callback"] }),
			}),
		);
		const reg = (await regRes!.json()) as { client_id: string };
		const { verifier, challenge } = await pkcePair();

		const authUrl = new URL("https://omacloud.computer/oauth/authorize");
		authUrl.searchParams.set("client_id", reg.client_id);
		authUrl.searchParams.set("redirect_uri", "https://claude.ai/api/mcp/auth_callback");
		authUrl.searchParams.set("response_type", "code");
		authUrl.searchParams.set("code_challenge", challenge);
		authUrl.searchParams.set("code_challenge_method", "S256");
		authUrl.searchParams.set("state", "st-pair");
		const authPage = await handleMcp(deps, new Request(authUrl));
		assert.equal(authPage?.status, 200);
		// CSP form-action must allow multi-hop HTTPS/loopback OAuth relay redirects in Chromium.
		assert.match(authPage!.headers.get("content-security-policy") ?? "", /form-action 'self' https: http:\/\/127\.0\.0\.1:\* http:\/\/localhost:\*;/);
		const html = await authPage!.text();
		const codeMatch = html.match(/data-code="([A-Z2-9]{4}-[A-Z2-9]{4})"/);
		const pollMatch = html.match(/data-poll="([0-9a-f]{64})"/);
		assert.ok(codeMatch && pollMatch, "authorize page should include pair code and poll token");
		const pairCode = codeMatch[1];
		const pollToken = pollMatch[1];
		assert.match(html, new RegExp(`omacloud mcp approve ${pairCode}`));

		// Verify raw pair code and poll token are never stored in D1.
		const d1Before = JSON.stringify([...pairings.values()]);
		assert.doesNotMatch(d1Before, new RegExp(pairCode.replace("-", "")));
		assert.doesNotMatch(d1Before, new RegExp(pollToken));

		// Wrong poll token is rejected on both prefs and status.
		const badPrefs = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/prefs", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: "0".repeat(64), folders: "Documents", read_only: true }),
			}),
		);
		assert.equal(badPrefs?.status, 403);
		const badStatus = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/status", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: "0".repeat(64) }),
			}),
		);
		assert.equal(badStatus?.status, 403);

		// 2. Browser narrows options via /oauth/pair/prefs, and status is still pending.
		const prefsRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/prefs", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken, folders: "Documents", read_only: true }),
			}),
		);
		assert.equal(prefsRes?.status, 200);
		const pendingRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/status", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken }),
			}),
		);
		assert.equal(((await pendingRes!.json()) as { status: string }).status, "pending");

		// 3. CLI approves via POST /oauth/pair (lowercase without dash also works).
		const pairRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode.toLowerCase().replace("-", ""), credential: makeWebCode(true) }),
			}),
		);
		assert.equal(pairRes?.status, 200);
		const pairJson = (await pairRes!.json()) as { ok: boolean; client_name: string; read_only: boolean; folders: string[] };
		assert.equal(pairJson.ok, true);
		assert.equal(pairJson.client_name, "Claude");
		assert.equal(pairJson.read_only, true);
		assert.deepEqual(pairJson.folders, ["Documents"]);

		// Second approval of the same code is rejected.
		const reuseRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, credential: makeWebCode(true) }),
			}),
		);
		assert.equal(reuseRes?.status, 404);

		// Verify zero vault secrets in D1 pairings or codes while waiting for browser poll.
		const d1AfterPair = JSON.stringify([[...pairings.values()], [...codes.values()]]);
		assert.doesNotMatch(d1AfterPair, /SUPER_SECRET_BUCKET_KEY/);
		assert.doesNotMatch(d1AfterPair, /MASTER_ENC_KEY_SECRET/);

		// 4. Browser polls /oauth/pair/status -> gets redirect URL and deletes pairing row atomically.
		const readyRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/status", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken }),
			}),
		);
		const ready = (await readyRes!.json()) as { status: string; redirect: string };
		assert.equal(ready.status, "ready");
		assert.equal(pairings.size, 0);
		const redir = new URL(ready.redirect);
		assert.equal(redir.origin + redir.pathname, "https://claude.ai/api/mcp/auth_callback");
		assert.equal(redir.searchParams.get("state"), "st-pair");
		const authCode = redir.searchParams.get("code") ?? "";
		assert.ok(authCode.startsWith("omc_cd_"));

		// Exchange code with PKCE -> read-only tools only (browser read_only pref applied!).
		const tokRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "authorization_code",
					code: authCode,
					client_id: reg.client_id,
					redirect_uri: "https://claude.ai/api/mcp/auth_callback",
					code_verifier: verifier,
				}).toString(),
			}),
		);
		const tok = (await tokRes!.json()) as { access_token: string };
		const toolsRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${tok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }),
			}),
		);
		const toolNames = ((await toolsRes!.json()) as { result: { tools: Array<{ name: string }> } }).result.tools.map((t) => t.name);
		assert.ok(!toolNames.includes("write_file"), "browser read_only toggle must restrict MCP tools");
		assert.equal(tokens.size, 1);

		// 5. /mcp/manage short-code pairing opens the connected apps list via POST session!
		const managePage = await handleMcp(deps, new Request("https://omacloud.computer/mcp/manage"));
		assert.equal(managePage?.status, 200);
		const mHtml = await managePage!.text();
		const mCode = mHtml.match(/data-code="([A-Z2-9]{4}-[A-Z2-9]{4})"/)?.[1] ?? "";
		const mPoll = mHtml.match(/data-poll="([0-9a-f]{64})"/)?.[1] ?? "";
		assert.ok(mCode && mPoll);

		const mPair = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: mCode, credential: makeWebCode(false) }),
			}),
		);
		assert.equal(mPair?.status, 200);
		assert.equal(((await mPair!.json()) as { purpose: string }).purpose, "manage");

		const mReady = (await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/pair/status", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ code: mCode, poll_token: mPoll }),
				}),
			)
		)!.json()) as { status: string; session: string };
		assert.equal(mReady.status, "ready");
		assert.ok(mReady.session);

		const listRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp/manage", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({ action: "session", session: mReady.session }).toString(),
			}),
		);
		assert.equal(listRes?.status, 200);
		const listHtml = await listRes!.text();
		assert.match(listHtml, /Claude/);
		assert.match(listHtml, /Revoke/);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("First-class Claude, Gemini, and Codex compatibility: RFC 8252 loopback CIMD, RFC 8707 resource, and discovery", async () => {
	assert.equal(redirectUriMatches("http://127.0.0.1/callback/d11", "http://127.0.0.1:45165/callback/d11"), true);
	assert.equal(redirectUriMatches("http://localhost/callback", "http://localhost:9999/callback"), true);
	assert.equal(redirectUriMatches("http://127.0.0.1/callback/d11", "http://127.0.0.1:45165/wrong"), false);
	assert.equal(redirectUriMatches("http://127.0.0.1:8080/cb", "http://127.0.0.1:9090/cb"), false);
	assert.equal(redirectUriMatches("https://claude.ai/cb", "https://claude.ai:8443/cb"), false);
	assert.equal(allowedResourceParam(undefined, "https://omacloud.computer"), true);
	assert.equal(allowedResourceParam("https://omacloud.computer/mcp", "https://omacloud.computer"), true);
	assert.equal(allowedResourceParam("https://omacloud.computer/mcp/", "https://omacloud.computer"), true);
	assert.equal(allowedResourceParam("https://evil.example/mcp", "https://omacloud.computer"), false);

	const { store } = memoryMcpStore();
	const cimdUrl = "https://chatgpt.com/oauth/codex/testclient/client.json";
	const deps = {
		store,
		site: "https://omacloud.computer",
		tokenKey: "test-master-token-key-at-least-32-bytes-long",
		createReader: fakeReaderFactory({ "note.md": "hi\n" }),
		now: () => 1_800_000_000,
		fetcher: (async (input: string | URL | Request) => {
			const u = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
			if (u === cimdUrl) {
				return new Response(
					JSON.stringify({
						client_id: cimdUrl,
						client_name: "Codex",
						redirect_uris: ["http://127.0.0.1/callback/testclient", "http://localhost/callback/testclient"],
						token_endpoint_auth_method: "none",
					}),
					{ status: 200, headers: { "content-type": "application/json" } },
				);
			}
			return new Response("not found", { status: 404 });
		}) as typeof fetch,
	};

	// Path-inserted discovery endpoints all return OAuth 2.1 metadata.
	for (const p of [
		"/.well-known/oauth-authorization-server",
		"/.well-known/oauth-authorization-server/mcp",
		"/.well-known/openid-configuration",
		"/.well-known/openid-configuration/mcp",
		"/mcp/.well-known/openid-configuration",
	]) {
		const res = await handleMcp(deps, new Request(`https://omacloud.computer${p}`));
		assert.equal(res?.status, 200, p);
		const meta = (await res!.json()) as { authorization_endpoint: string; client_id_metadata_document_supported: boolean };
		assert.equal(meta.authorization_endpoint, "https://omacloud.computer/oauth/authorize", p);
		assert.equal(meta.client_id_metadata_document_supported, true, p);
	}

	// Unauthenticated non-HTML GET /mcp returns 401 with WWW-Authenticate resource_metadata challenge.
	const unauthGet = await handleMcp(deps, new Request("https://omacloud.computer/mcp", { headers: { accept: "text/event-stream" } }));
	assert.equal(unauthGet?.status, 401);
	assert.match(unauthGet?.headers.get("www-authenticate") ?? "", /resource_metadata=/);

	// Codex CIMD with ephemeral loopback port + RFC 8707 resource parameter succeeds with "Connect Codex".
	const { challenge } = await pkcePair();
	const codexUrl = new URL("https://omacloud.computer/oauth/authorize");
	codexUrl.searchParams.set("response_type", "code");
	codexUrl.searchParams.set("client_id", cimdUrl);
	codexUrl.searchParams.set("redirect_uri", "http://127.0.0.1:45165/callback/testclient");
	codexUrl.searchParams.set("code_challenge", challenge);
	codexUrl.searchParams.set("code_challenge_method", "S256");
	codexUrl.searchParams.set("state", "st-codex");
	codexUrl.searchParams.set("resource", "https://omacloud.computer/mcp");
	const codexPage = await handleMcp(deps, new Request(codexUrl));
	assert.equal(codexPage?.status, 200);
	assert.match(await codexPage!.text(), /Connect Codex/);

	// Foreign RFC 8707 resource parameter is rejected with invalid_target.
	codexUrl.searchParams.set("resource", "https://evil.example/mcp");
	const badResource = await handleMcp(deps, new Request(codexUrl));
	assert.equal(badResource?.status, 400);
	assert.equal(((await badResource!.json()) as { error: string }).error, "invalid_target");
});

test("resolveUserCredential enforces sealed web-link byte limit before buffering", async () => {
	const b64url = (bytes: Uint8Array) =>
		btoa(String.fromCharCode(...bytes))
			.replace(/\+/g, "-")
			.replace(/\//g, "_")
			.replace(/=+$/, "");
	const seed = b64url(new Uint8Array(32).fill(9));
	const addr = b64url(new TextEncoder().encode("https://example.r2.cloudflarestorage.com/b/link"));
	const link = `https://omacloud.computer/#link=${seed}.${addr}`;

	// Oversized Content-Length rejected with 0 pulls.
	let pulls = 0;
	let cancelled = false;
	const stream = new ReadableStream<Uint8Array>(
		{
			pull(controller) {
				pulls++;
				controller.enqueue(new Uint8Array(1024));
			},
			cancel() {
				cancelled = true;
			},
		},
		{ highWaterMark: 0 },
	);
	await assert.rejects(
		resolveUserCredential(link, {
			createReader: fakeReaderFactory({}),
			fetcher: (async () => new Response(stream, { status: 200, headers: { "content-length": "1048576" } })) as typeof fetch,
		}),
		(err: unknown) => err instanceof RefusedError && /too large/i.test(err.message),
	);
	assert.equal(pulls, 0);
	assert.equal(cancelled, true);

	// Chunked oversized stream aborts mid-stream without buffering full payload.
	let chunkPulls = 0;
	let chunkCancelled = false;
	const chunkStream = new ReadableStream<Uint8Array>(
		{
			pull(controller) {
				chunkPulls++;
				controller.enqueue(new Uint8Array(64 * 1024));
			},
			cancel() {
				chunkCancelled = true;
			},
		},
		{ highWaterMark: 0 },
	);
	await assert.rejects(
		resolveUserCredential(link, {
			createReader: fakeReaderFactory({}),
			fetcher: (async () => new Response(chunkStream, { status: 200 })) as typeof fetch,
		}),
		(err: unknown) => err instanceof RefusedError && /too large/i.test(err.message),
	);
	assert.equal(chunkPulls, 5, "should abort on 5th 64 KiB chunk (> 256 KiB)");
	assert.equal(chunkCancelled, true);
});

test("hosted /mcp requires an active paid or trialing plan when paidApi is configured, while /mcp/manage stays free", async () => {
	const { store } = memoryMcpStore();
	const subscribers = new Map<string, Subscriber>();
	const storageRows = new Map<string, Storage>();
	const paidStore: Store = {
		subscriber: async (i) => subscribers.get(i) ?? null,
		bySubscription: async (s) => [...subscribers.values()].find((x) => x.subscription === s) ?? null,
		putSubscriber: async (s) => void subscribers.set(s.id, s),
		storage: async (i) => storageRows.get(i) ?? null,
		storageOf: async (a) => [...storageRows.values()].find((s) => s.account === a) ?? null,
		storageByBucket: async (b) => [...storageRows.values()].find((s) => s.bucket === b) ?? null,
		endedStorage: async () => [],
		putStorage: async (s) => void storageRows.set(s.subscriber, s),
		dropStorage: async () => {},
		inUse: async () => [],
		freeGiven: async () => 0,
		noteFree: async () => {},
		forgetFree: async () => {},
	};
	const paidApi: Paid = {
		store: paidStore,
		site: "https://omacloud.computer",
		stripeKey: "sk_test",
		stripeWebhookSecret: "whsec",
		stripeProduct: "prod_test",
		buckets: { token: "r2", account: "acct-hosted" },
		fetch: globalThis.fetch,
		now: () => 1_800_000_000,
	};

	const planKey = "b".repeat(64);
	const subId = Buffer.from(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(planKey))).toString("hex");
	const hostedBucket = `omacloud-${subId.slice(0, 32)}`;
	const hostedEndpoint = "https://acct-hosted.r2.cloudflarestorage.com";
	storageRows.set(subId, { subscriber: subId, bucket: hostedBucket, key: "k1", ended: 0 });

	const makeCode = (endpoint: string, bucket: string) =>
		`omacloud-web-${btoa(
			JSON.stringify({
				v: 2,
				endpoint,
				bucket,
				root: "",
				region: "auto",
				key: "AKIA_TEST_KEY",
				secret: "SUPER_SECRET_BUCKET_KEY",
				master: { encrypt: "MASTER_ENC_KEY_SECRET", mac: { k: "k", r: "r" } },
			}),
		)
			.replace(/\+/g, "-")
			.replace(/\//g, "_")
			.replace(/=+$/, "")}`;

	const hostedCode = makeCode(hostedEndpoint, hostedBucket);
	const byoCode = makeCode("https://other.r2.cloudflarestorage.com", "my-own-bucket");
	const byoAccountHash = await accountIdentityHash({ endpoint: "https://other.r2.cloudflarestorage.com", bucket: "my-own-bucket" });

	const origFetch = globalThis.fetch;
	globalThis.fetch = makeFakeS3Fetch([]);

	try {
		const deps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-token-key-for-paid-mcp",
			paidApi,
			createReader: fakeReaderFactory({ "notes.md": "hello" }),
			now: () => 1_800_000_000,
		};

		// Register OAuth client
		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ client_name: "Claude", redirect_uris: ["https://claude.ai/api/mcp/auth_callback"] }),
			}),
		);
		const reg = (await regRes!.json()) as { client_id: string };
		const { verifier, challenge } = await pkcePair();

		const startPair = async () => {
			const u = new URL("https://omacloud.computer/oauth/authorize");
			u.searchParams.set("response_type", "code");
			u.searchParams.set("client_id", reg.client_id);
			u.searchParams.set("redirect_uri", "https://claude.ai/api/mcp/auth_callback");
			u.searchParams.set("code_challenge", challenge);
			u.searchParams.set("code_challenge_method", "S256");
			u.searchParams.set("state", "s1");
			const page = await (await handleMcp(deps, new Request(u)))!.text();
			const pairCode = page.match(/data-code="([A-Z0-9-]+)"/)?.[1]!;
			const pollToken = page.match(/data-poll="([0-9a-f]+)"/)?.[1]!;
			const csrf = page.match(/name="csrf" value="([^"]+)"/)?.[1]!;
			return { pairCode, pollToken, csrf };
		};

		// 1. Free 1 GB hosted bucket gets 20 free remote MCP preview calls (no card upfront)
		const p1 = await startPair();
		const freePair = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: p1.pairCode, credential: hostedCode }),
			}),
		);
		assert.equal(freePair?.status, 200);
		const freePairBody = (await freePair!.json()) as { ok: boolean; preview_remaining?: number };
		assert.equal(freePairBody.ok, true);
		assert.equal(freePairBody.preview_remaining, MCP_FREE_PREVIEW_CALLS);

		const freePoll = await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/pair/status", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ code: p1.pairCode, poll_token: p1.pollToken }),
				}),
			)
		)!.json();
		const freeCode = new URL((freePoll as { redirect: string }).redirect).searchParams.get("code")!;
		const freeTokRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "authorization_code",
					code: freeCode,
					client_id: reg.client_id,
					code_verifier: verifier,
				}).toString(),
			}),
		);
		const freeTok = (await freeTokRes!.json()) as { access_token: string; refresh_token: string };

		// Non-tool calls (tools/list) do not burn preview quota
		const freeList = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${freeTok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 100, method: "tools/list" }),
			}),
		);
		assert.equal(freeList?.status, 200);

		// Run all 20 preview tool calls; calls 18..20 include a soft remaining-calls note
		for (let i = 1; i <= MCP_FREE_PREVIEW_CALLS; i++) {
			const res = await handleMcp(
				deps,
				new Request("https://omacloud.computer/mcp", {
					method: "POST",
					headers: { "content-type": "application/json", authorization: `Bearer ${freeTok.access_token}` },
					body: JSON.stringify({ jsonrpc: "2.0", id: i, method: "tools/call", params: { name: "list_files", arguments: {} } }),
				}),
			);
			assert.equal(res?.status, 200);
			const body = (await res!.json()) as { result: { isError: boolean; content: Array<{ text: string }> } };
			assert.equal(body.result.isError, false, `preview call ${i} should succeed`);
			if (i <= MCP_FREE_PREVIEW_CALLS - 4) {
				assert.doesNotMatch(body.result.content[0].text, /Omacloud preview:/);
			} else if (i >= MCP_FREE_PREVIEW_CALLS - 2) {
				assert.match(body.result.content[0].text, /Omacloud preview:/);
			}
		}

		// 21st tool call hits the preview limit and links straight to the 14-day free trial
		const overLimit = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${freeTok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 21, method: "tools/call", params: { name: "list_files", arguments: {} } }),
			}),
		);
		assert.equal(overLimit?.status, 200);
		const overBody = (await overLimit!.json()) as { result: { isError: boolean; content: Array<{ text: string }> } };
		assert.equal(overBody.result.isError, true);
		assert.match(overBody.result.content[0].text, /20 free hosted remote MCP preview calls/);
		assert.ok(overBody.result.content[0].text.includes(`/subscribe/${subId}?plan=100gb`));

		// Exhausted account cannot re-pair or authorize without upgrading (revoking/re-pairing does not reset counter)
		const pExhausted = await startPair();
		const exhaustedPair = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pExhausted.pairCode, credential: hostedCode }),
			}),
		);
		assert.equal(exhaustedPair?.status, 402);
		const exhaustedErr = (await exhaustedPair!.json()) as { error: string; subscribe_url?: string };
		assert.equal(exhaustedErr.error, "subscription_required");
		assert.equal(exhaustedErr.subscribe_url, `https://omacloud.computer/subscribe/${subId}?plan=100gb`);

		// 2. Exhausted /oauth/authorize POST renders error + 1-click trial link
		const authDeny = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/authorize", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					client_id: reg.client_id,
					redirect_uri: "https://claude.ai/api/mcp/auth_callback",
					response_type: "code",
					state: "s1",
					code_challenge: challenge,
					code_challenge_method: "S256",
					scope: "omacloud",
					csrf: pExhausted.csrf,
					credential: hostedCode,
					decision: "allow",
				}).toString(),
			}),
		);
		assert.equal(authDeny?.status, 200);
		const denyHtml = await authDeny!.text();
		assert.match(denyHtml, /14-day free trial/);
		assert.ok(denyHtml.includes(`/subscribe/${subId}?plan=100gb`));

		// 3. /mcp/manage stays free even for exhausted/unpaid accounts
		const managePage = await (await handleMcp(deps, new Request("https://omacloud.computer/mcp/manage")))!.text();
		const manageCode = managePage.match(/data-code="([A-Z0-9-]+)"/)?.[1]!;
		const manageApprove = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: manageCode, credential: byoCode }),
			}),
		);
		assert.equal(manageApprove?.status, 200);

		// 4. Upgrading to trialing 100gb unlocks the existing token immediately with zero re-pairing, AND allows new pairing
		subscribers.set(subId, { id: subId, customer: "cus_1", subscription: "sub_1", status: "trialing", until: 1_801_209_600, plan: "100gb" });
		const unlockedExisting = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${freeTok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 22, method: "tools/call", params: { name: "list_files", arguments: {} } }),
			}),
		);
		assert.equal(unlockedExisting?.status, 200);
		const unlockedBody = (await unlockedExisting!.json()) as { result: { isError: boolean; content: Array<{ text: string }> } };
		assert.equal(unlockedBody.result.isError, false);
		assert.doesNotMatch(unlockedBody.result.content[0].text, /Omacloud preview:/);

		const paidPair = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pExhausted.pairCode, credential: hostedCode }),
			}),
		);
		assert.equal(paidPair?.status, 200);
		const pollRes = await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/pair/status", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ code: pExhausted.pairCode, poll_token: pExhausted.pollToken }),
				}),
			)
		)!.json();
		const authCode = new URL((pollRes as { redirect: string }).redirect).searchParams.get("code")!;
		const tokRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "authorization_code",
					code: authCode,
					client_id: reg.client_id,
					code_verifier: verifier,
				}).toString(),
			}),
		);
		const tok = (await tokRes!.json()) as { access_token: string; refresh_token: string };

		// Active trial calls tools cleanly
		const okCall = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${tok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }),
			}),
		);
		assert.equal(okCall?.status, 200);

		// 5. BYO subscriber with Authorization: Bearer <planKey> also succeeds
		const p2 = await startPair();
		const byoPaid = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${planKey}` },
				body: JSON.stringify({ code: p2.pairCode, credential: byoCode }),
			}),
		);
		assert.equal(byoPaid?.status, 200);

		// 6. Once subscription cancels, existing tokens immediately stop serving & cannot refresh
		subscribers.set(subId, { id: subId, customer: "cus_1", subscription: "sub_1", status: "canceled", until: 1_800_000_000, plan: "100gb" });
		const blockedTool = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${tok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "list_files", arguments: {} } }),
			}),
		);
		assert.equal(blockedTool?.status, 200);
		const blockedBody = (await blockedTool!.json()) as { result: { isError: boolean; content: Array<{ text: string }> } };
		assert.equal(blockedBody.result.isError, true);
		assert.match(blockedBody.result.content[0].text, /14-day free trial/);

		const blockedInit = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${tok.access_token}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 3, method: "tools/list" }),
			}),
		);
		assert.equal(blockedInit?.status, 402);

		const blockedRefresh = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/token", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({
					grant_type: "refresh_token",
					refresh_token: tok.refresh_token,
					client_id: reg.client_id,
				}).toString(),
			}),
		);
		assert.equal(blockedRefresh?.status, 403);

		// 7. Operator allowlist (`mcpAllowAccounts`) permits an allowlisted account without Stripe
		const p3 = await startPair();
		const allowedDeps = { ...deps, mcpAllowAccounts: new Set([byoAccountHash]) };
		const allowedPair = await handleMcp(
			allowedDeps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: p3.pairCode, credential: byoCode }),
			}),
		);
		assert.equal(allowedPair?.status, 200);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("MCP OAuth endpoints harden malformed JSON, security headers, and non-duplicate navigation links", async () => {
	const { store } = memoryMcpStore();
	const deps: McpDeps = {
		store,
		site: "https://omacloud.computer",
		tokenKey: "test-master-token-key-0123456789abcdef",
		now: () => 1_750_000_000,
	};

	const badJson = await handleMcp(
		deps,
		new Request("https://omacloud.computer/oauth/token", {
			method: "POST",
			headers: { "content-type": "application/json" },
			body: "{not-json",
		}),
	);
	assert.equal(badJson?.status, 400);
	assert.equal(badJson?.headers.get("x-content-type-options"), "nosniff");
	assert.equal(badJson?.headers.get("cache-control"), "no-store");

	const arrayJson = await handleMcp(
		deps,
		new Request("https://omacloud.computer/oauth/token", {
			method: "POST",
			headers: { "content-type": "application/json" },
			body: "[]",
		}),
	);
	assert.equal(arrayJson?.status, 400);

	// /mcp HTML renders Manage AI apps once (header only) and carries Permissions-Policy + no-store
	const mcpPage = await handleMcp(
		deps,
		new Request("https://omacloud.computer/mcp", { headers: { accept: "text/html" } }),
	);
	assert.equal(mcpPage?.status, 200);
	assert.equal(mcpPage?.headers.get("permissions-policy"), "camera=(), microphone=(), geolocation=()");
	const mcpHtml = await mcpPage!.text();
	assert.equal(mcpHtml.match(/href="\/mcp\/manage"/g)?.length, 1);

	// /mcp/manage links back to /mcp rather than linking to itself
	const managePage = await handleMcp(deps, new Request("https://omacloud.computer/mcp/manage"));
	assert.equal(managePage?.status, 200);
	const manageHtml = await managePage!.text();
	assert.match(manageHtml, /href="\/mcp"[^>]*>Connect AI<\/a>/);
	assert.doesNotMatch(manageHtml, /<header>.*href="\/mcp\/manage"/);

	// Deny redirect from /oauth/authorize carries no-store + no-referrer
	const regRes = await handleMcp(
		deps,
		new Request("https://omacloud.computer/oauth/register", {
			method: "POST",
			headers: { "content-type": "application/json" },
			body: JSON.stringify({ redirect_uris: ["https://claude.ai/api/mcp/auth_callback"] }),
		}),
	);
	const reg = (await regRes!.json()) as { client_id: string };
	const authGet = await handleMcp(
		deps,
		new Request(
			`https://omacloud.computer/oauth/authorize?client_id=${reg.client_id}&redirect_uri=${encodeURIComponent("https://claude.ai/api/mcp/auth_callback")}&response_type=code&code_challenge=abc1234567890123456789012345678901234567890123&code_challenge_method=S256&state=s1`,
		),
	);
	const authHtml = await authGet!.text();
	assert.equal(authHtml.match(/href="\/mcp\/manage"/g)?.length, 1);
	const csrf = authHtml.match(/name="csrf" value="([^"]+)"/)![1];
	const denyRes = await handleMcp(
		deps,
		new Request("https://omacloud.computer/oauth/authorize", {
			method: "POST",
			headers: { "content-type": "application/x-www-form-urlencoded" },
			body: new URLSearchParams({
				client_id: reg.client_id,
				redirect_uri: "https://claude.ai/api/mcp/auth_callback",
				response_type: "code",
				code_challenge: "abc1234567890123456789012345678901234567890123",
				code_challenge_method: "S256",
				state: "s1",
				csrf,
				decision: "deny",
			}).toString(),
		}),
	);
	assert.equal(denyRes?.status, 302);
	assert.equal(denyRes?.headers.get("cache-control"), "no-store");
	assert.equal(denyRes?.headers.get("referrer-policy"), "no-referrer");
});
