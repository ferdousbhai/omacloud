import assert from "node:assert/strict";
import { createHash } from "node:crypto";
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
	d1McpStore,
	decryptPairResult,
	handleMcp,
	normalizePairCode,
	redirectUriMatches,
} from "../src/mcp.ts";
import {
	MAX_KEY_ATTEMPTS,
	MAX_READ_BYTES,
	MAX_WRITE_BYTES,
	RefusedError,
	RemoteVault,
	type StorageBackend,
	type WasmReader,
	accountIdentityHash,
	isPublicHttpsUrl,
	normalizePath,
	resolveUserCredential,
} from "../src/mcp-vault.ts";
import type { Paid, Storage, Store, Subscriber } from "../src/paid.ts";

const DEFAULT_REPO_ID = "11".repeat(32);

async function makeBrowserPairKey(): Promise<{ keyPair: CryptoKeyPair; pubRaw: Uint8Array; pubB64: string }> {
	const keyPair = (await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"])) as CryptoKeyPair;
	const pubRaw = new Uint8Array((await crypto.subtle.exportKey("raw", keyPair.publicKey)) as ArrayBuffer);
	let bin = "";
	for (const b of pubRaw) bin += String.fromCharCode(b);
	const pubB64 = btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
	return { keyPair, pubRaw, pubB64 };
}

async function registerBrowserPairKey(
	deps: McpDeps,
	code: string,
	pollToken: string,
): Promise<{ keyPair: CryptoKeyPair; pubRaw: Uint8Array; pubB64: string }> {
	const kp = await makeBrowserPairKey();
	const res = await handleMcp(
		deps,
		new Request("https://omacloud.computer/oauth/pair/key", {
			method: "POST",
			headers: { "content-type": "application/json" },
			body: JSON.stringify({ code, poll_token: pollToken, public_key: kp.pubB64 }),
		}),
	);
	assert.equal(res?.status, 200);
	assert.equal(((await res!.json()) as { ok: boolean }).ok, true);
	return kp;
}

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
		async putCode(row, now = Math.floor(Date.now() / 1000)) {
			for (const [k, v] of codes) {
				if (v.expires_at < now) codes.delete(k);
			}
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
		async setPairingPublicKey(id, publicKey) {
			const row = pairings.get(id);
			if (!row || row.status !== "pending" || row.public_key !== null) return false;
			row.public_key = publicKey;
			return true;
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
			if (!row || row.status !== "pending" || !row.public_key) return false;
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
		async pruneExpired(now) {
			for (const [k, v] of codes) {
				if (v.expires_at < now) codes.delete(k);
			}
			for (const [k, v] of pairings) {
				if (v.expires_at < now) pairings.delete(k);
			}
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

	return async () => {
		let fp = "";
		return {
			open(password, keyFile) {
				fp = createHash("sha256").update("fake-open:").update(password).update(keyFile).digest("hex");
			},
			openKey(master) {
				fp = createHash("sha256").update("fake-key:").update(master).digest("hex");
			},
			keyFingerprint() {
				if (!fp) throw new Error("the repository isn't open");
				return fp;
			},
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
		};
	};
}

function makeFakeS3Fetch(puts: Array<{ key: string; body: string }>, repoIdByBucket?: Record<string, string>): typeof fetch {
	const enc = new TextEncoder();
	const listXml = (keys: string[]) =>
		`<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key><LastModified>2026-12-18T10:00:00Z</LastModified></Contents>`).join("")}</ListBucketResult>`;
	return (async (input: string | URL | Request, init?: RequestInit) => {
		const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
		const method = init?.method ?? "GET";
		const bucket = url.pathname.split("/").filter(Boolean)[0] ?? "";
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
		if (key === "config") {
			const repoId = repoIdByBucket?.[bucket] ?? DEFAULT_REPO_ID;
			return new Response(JSON.stringify({ version: 2, id: repoId }), { status: 200 });
		}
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
		assert.ok(html.includes("MCP code, web code, or web link"), "fallback label recommends MCP code first");
		assert.ok(
			html.indexOf("omacloud mcp code") < html.indexOf("28-character recovery code"),
			"consent page recommends separate MCP code ahead of recovery code",
		);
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
		assert.match(authPage!.headers.get("content-security-policy") ?? "", /form-action 'self' https: http:\/\/127\.0\.0\.1:\* http:\/\/localhost:\* http:\/\/\[::1\]:\*;/);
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

		// 2. Browser registers its ephemeral ECDH P-256 public key (private key stays in RAM).
		// Approving before key registration is refused (never falls back to symmetric code wrapping).
		const earlyPair = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, credential: makeWebCode(true) }),
			}),
		);
		assert.equal(earlyPair?.status, 409);
		assert.equal(((await earlyPair!.json()) as { error: string }).error, "pairing_not_ready");

		const browserKey = await registerBrowserPairKey(deps, pairCode, pollToken);
		// Re-registering with the same key is idempotent; overwriting with a different key is rejected.
		const sameKeyRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/key", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken, public_key: browserKey.pubB64 }),
			}),
		);
		assert.equal(sameKeyRes?.status, 200);
		const otherKey = await makeBrowserPairKey();
		const swapKeyRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/key", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken, public_key: otherKey.pubB64 }),
			}),
		);
		assert.equal(swapKeyRes?.status, 409);

		// Browser narrows options via /oauth/pair/prefs, and status is still pending.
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

		// Verify zero vault secrets AND zero plaintext auth-code in D1 pairings or codes while waiting for browser poll.
		const d1AfterPair = JSON.stringify([[...pairings.values()], [...codes.values()]]);
		assert.doesNotMatch(d1AfterPair, /SUPER_SECRET_BUCKET_KEY/);
		assert.doesNotMatch(d1AfterPair, /MASTER_ENC_KEY_SECRET/);
		assert.doesNotMatch(d1AfterPair, /omc_cd_/);

		// Wrong browser private key cannot decrypt the D1 wrapped_result even knowing the pair code.
		const storedEncrypted = [...pairings.values()][0]?.wrapped_result ?? "";
		assert.ok(storedEncrypted.startsWith("v1."));
		assert.doesNotMatch(storedEncrypted, /auth_callback|omc_cd_/);
		assert.equal(await decryptPairResult(otherKey.keyPair.privateKey, otherKey.pubRaw, pairCode, storedEncrypted), null);

		// 4. Browser polls /oauth/pair/status -> gets E2E-encrypted payload (server never unwraps) and deletes pairing row atomically.
		const readyRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair/status", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, poll_token: pollToken }),
			}),
		);
		const ready = (await readyRes!.json()) as { status: string; encrypted?: string; redirect?: string };
		assert.equal(ready.status, "ready");
		assert.equal(ready.redirect, undefined, "server must never return plaintext redirect");
		assert.ok(ready.encrypted?.startsWith("v1."));
		assert.equal(pairings.size, 0);

		const decrypted = await decryptPairResult(browserKey.keyPair.privateKey, browserKey.pubRaw, pairCode, ready.encrypted!);
		assert.ok(decrypted?.redirect, "browser private key decrypts redirect");
		const redir = new URL(decrypted.redirect);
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
		const mKey = await registerBrowserPairKey(deps, mCode, mPoll);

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
		)!.json()) as { status: string; encrypted?: string };
		assert.equal(mReady.status, "ready");
		const mDecrypted = await decryptPairResult(mKey.keyPair.privateKey, mKey.pubRaw, mCode, mReady.encrypted ?? "");
		assert.ok(mDecrypted?.session);

		const listRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp/manage", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({ action: "session", session: mDecrypted.session }).toString(),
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

	const makeCode = (endpoint: string, bucket: string, masterSeed = "MASTER_ENC_KEY_SECRET") =>
		`omacloud-web-${btoa(
			JSON.stringify({
				v: 2,
				endpoint,
				bucket,
				root: "",
				region: "auto",
				key: "AKIA_TEST_KEY",
				secret: "SUPER_SECRET_BUCKET_KEY",
				master: { encrypt: masterSeed, mac: { k: "k", r: "r" } },
			}),
		)
			.replace(/\+/g, "-")
			.replace(/\//g, "_")
			.replace(/=+$/, "")}`;

	const hostedRepoId = "22".repeat(32);
	const byoRepoId = "33".repeat(32);
	const hostedCode = makeCode(hostedEndpoint, hostedBucket, "HOSTED_MASTER_KEY");
	const byoMaster = JSON.stringify({ encrypt: "BYO_MASTER_KEY", mac: { k: "k", r: "r" } });
	const byoCode = makeCode("https://other.r2.cloudflarestorage.com", "my-own-bucket", "BYO_MASTER_KEY");
	const byoKeyFp = createHash("sha256").update("fake-key:").update(byoMaster).digest("hex");
	const byoAccountHash = await accountIdentityHash({ repoId: byoRepoId, keyFingerprint: byoKeyFp });

	const origFetch = globalThis.fetch;
	globalThis.fetch = makeFakeS3Fetch([], {
		[hostedBucket]: hostedRepoId,
		"my-own-bucket": byoRepoId,
	});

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
			const browserKey = await registerBrowserPairKey(deps, pairCode, pollToken);
			return { pairCode, pollToken, csrf, browserKey };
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

		const freePoll = (await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/pair/status", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ code: p1.pairCode, poll_token: p1.pollToken }),
				}),
			)
		)!.json()) as { encrypted: string };
		const freeDecrypted = await decryptPairResult(p1.browserKey.keyPair.privateKey, p1.browserKey.pubRaw, p1.pairCode, freePoll.encrypted);
		const freeCode = new URL(freeDecrypted!.redirect).searchParams.get("code")!;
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
		const managePoll = managePage.match(/data-poll="([0-9a-f]+)"/)?.[1]!;
		await registerBrowserPairKey(deps, manageCode, managePoll);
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
		const pollRes = (await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/pair/status", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ code: pExhausted.pairCode, poll_token: pExhausted.pollToken }),
				}),
			)
		)!.json()) as { encrypted: string };
		const paidDecrypted = await decryptPairResult(
			pExhausted.browserKey.keyPair.privateKey,
			pExhausted.browserKey.pubRaw,
			pExhausted.pairCode,
			pollRes.encrypted,
		);
		const authCode = new URL(paidDecrypted!.redirect).searchParams.get("code")!;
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

test("CRIT-2: Dropbox users sharing appKey and /Omacloud root get isolated account hashes, tokens, preview quotas, and allowlists", async () => {
	const origFetch = globalThis.fetch;
	const tenants: Record<string, { accessToken: string; repoId: string }> = {
		"rt-alice-1": { accessToken: "at-alice", repoId: "aa".repeat(32) },
		"rt-alice-rotated": { accessToken: "at-alice", repoId: "aa".repeat(32) },
		"rt-bob-1": { accessToken: "at-bob", repoId: "bb".repeat(32) },
	};
	const repoByAccess: Record<string, string> = {
		"at-alice": "aa".repeat(32),
		"at-bob": "bb".repeat(32),
	};
	globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
		const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
		if (url === "https://api.dropboxapi.com/oauth2/token") {
			const params = new URLSearchParams(String(init?.body ?? ""));
			const rt = params.get("refresh_token") ?? "";
			const hit = tenants[rt];
			if (!hit) return new Response("invalid_grant", { status: 400 });
			return Response.json({ access_token: hit.accessToken, expires_in: 3600 });
		}
		const auth = new Headers(init?.headers).get("authorization") ?? "";
		const tok = auth.replace(/^Bearer\s+/i, "");
		const repoId = repoByAccess[tok];
		if (!repoId) return new Response("unauthorized", { status: 401 });
		if (url === "https://api.dropboxapi.com/2/files/list_folder") {
			const arg = JSON.parse(String(init?.body ?? "{}")) as { path?: string };
			if (arg.path?.endsWith("/heads")) return Response.json({ entries: [{ ".tag": "file", name: "1.json", server_modified: "2026-12-18T10:00:00Z" }], has_more: false });
			if (arg.path?.endsWith("/snapshots")) return Response.json({ entries: [{ ".tag": "file", name: "snap-new", server_modified: "2026-12-18T10:00:00Z" }], has_more: false });
			if (arg.path?.endsWith("/index")) return Response.json({ entries: [{ ".tag": "file", name: "idx1", server_modified: "2026-12-18T10:00:00Z" }], has_more: false });
			return Response.json({ entries: [], has_more: false });
		}
		if (url === "https://content.dropboxapi.com/2/files/download") {
			const arg = JSON.parse(new Headers(init?.headers).get("dropbox-api-arg") ?? "{}") as { path?: string };
			if (arg.path?.endsWith("/config")) return Response.json({ version: 2, id: repoId });
			if (arg.path?.endsWith("/heads/1.json")) return Response.json({ snapshot: "snap-new" });
			if (arg.path?.endsWith("/snapshots/snap-new")) return Response.json({ time: "2026-12-18T10:00:00Z", tree: "tree-root-new", hostname: "laptop" });
			return new Response("ok", { status: 200 });
		}
		return new Response("not found", { status: 404 });
	}) as typeof fetch;

	const makeDropboxCode = (refreshToken: string, masterSeed: string) =>
		`omacloud-web-${btoa(
			JSON.stringify({
				v: 2,
				dropbox: { app_key: "337rl43cn3fcoj8", refresh_token: refreshToken, root: "/Omacloud" },
				master: { encrypt: masterSeed, mac: { k: "k", r: "r" } },
			}),
		)
			.replace(/\+/g, "-")
			.replace(/\//g, "_")
			.replace(/=+$/, "")}`;

	try {
		const { store, tokens } = memoryMcpStore();
		const paidApi: Paid = {
			store: {
				subscriber: async () => null,
				bySubscription: async () => null,
				putSubscriber: async () => {},
				storage: async () => null,
				storageOf: async () => null,
				endedStorage: async () => [],
				putStorage: async () => {},
				dropStorage: async () => {},
				inUse: async () => [],
				freeGiven: async () => 0,
				noteFree: async () => {},
				forgetFree: async () => {},
			},
			site: "https://omacloud.computer",
			stripeKey: "sk_test",
			stripeWebhookSecret: "whsec",
			stripeProduct: "prod_test",
			buckets: { token: "r2", account: "acct" },
			fetch: globalThis.fetch,
			now: () => 1_800_000_000,
		};
		const aliceMaster = JSON.stringify({ encrypt: "ALICE_KEY", mac: { k: "k", r: "r" } });
		const aliceHash = await accountIdentityHash({
			repoId: "aa".repeat(32),
			keyFingerprint: createHash("sha256").update("fake-key:").update(aliceMaster).digest("hex"),
		});
		const deps: McpDeps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-token-key-dropbox-isolation-32b",
			paidApi,
			mcpAllowAccounts: new Set([aliceHash]),
			createReader: fakeReaderFactory({ "doc.md": "hi" }),
			now: () => 1_800_000_000,
		};

		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ client_name: "AliceApp", redirect_uris: ["https://claude.ai/cb"] }),
			}),
		);
		const reg = (await regRes!.json()) as { client_id: string };
		const { verifier, challenge } = await pkcePair();

		const authorizeDropbox = async (cred: string, folders = "") => {
			const u = new URL("https://omacloud.computer/oauth/authorize");
			u.searchParams.set("response_type", "code");
			u.searchParams.set("client_id", reg.client_id);
			u.searchParams.set("redirect_uri", "https://claude.ai/cb");
			u.searchParams.set("code_challenge", challenge);
			u.searchParams.set("code_challenge_method", "S256");
			u.searchParams.set("state", "s");
			const html = await (await handleMcp(deps, new Request(u)))!.text();
			const csrf = html.match(/name="csrf" value="([^"]+)"/)![1];
			const post = await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/authorize", {
					method: "POST",
					headers: { "content-type": "application/x-www-form-urlencoded" },
					body: new URLSearchParams({
						client_id: reg.client_id,
						redirect_uri: "https://claude.ai/cb",
						response_type: "code",
						code_challenge: challenge,
						code_challenge_method: "S256",
						state: "s",
						csrf,
						decision: "allow",
						credential: cred,
						folders,
					}).toString(),
				}),
			);
			assert.equal(post?.status, 302);
			const code = new URL(post!.headers.get("location")!).searchParams.get("code")!;
			const tok = (await (
				await handleMcp(
					deps,
					new Request("https://omacloud.computer/oauth/token", {
						method: "POST",
						headers: { "content-type": "application/x-www-form-urlencoded" },
						body: new URLSearchParams({
							grant_type: "authorization_code",
							code,
							client_id: reg.client_id,
							code_verifier: verifier,
						}).toString(),
					}),
				)
			)!.json()) as { access_token: string };
			return tok.access_token;
		};

		const aliceCode1 = makeDropboxCode("rt-alice-1", "ALICE_KEY");
		const aliceCodeRotated = makeDropboxCode("rt-alice-rotated", "ALICE_KEY");
		const bobCode = makeDropboxCode("rt-bob-1", "BOB_KEY");

		const aliceToken = await authorizeDropbox(aliceCode1, "Documents");
		const bobToken = await authorizeDropbox(bobCode, "Work");

		const [rowA, rowB] = [...tokens.values()];
		assert.notEqual(rowA.account_hash, rowB.account_hash, "distinct Dropbox users must never share account_hash");
		assert.equal(rowA.account_hash, aliceHash);

		// Alice's MCP_ALLOW_ACCOUNTS entry does NOT grant Bob unlimited calls; Bob consumes his own preview quota.
		for (let i = 0; i < MCP_FREE_PREVIEW_CALLS; i++) {
			const r = await handleMcp(
				deps,
				new Request("https://omacloud.computer/mcp", {
					method: "POST",
					headers: { "content-type": "application/json", authorization: `Bearer ${bobToken}` },
					body: JSON.stringify({ jsonrpc: "2.0", id: i, method: "tools/call", params: { name: "list_files", arguments: {} } }),
				}),
			);
			assert.equal(((await r!.json()) as { result: { isError: boolean } }).result.isError, false);
		}
		const bobOver = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${bobToken}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 99, method: "tools/call", params: { name: "list_files", arguments: {} } }),
			}),
		);
		assert.equal(((await bobOver!.json()) as { result: { isError: boolean } }).result.isError, true);
		// Alice is unaffected by Bob exhausting preview calls.
		const aliceOk = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp", {
				method: "POST",
				headers: { "content-type": "application/json", authorization: `Bearer ${aliceToken}` },
				body: JSON.stringify({ jsonrpc: "2.0", id: 100, method: "tools/call", params: { name: "list_files", arguments: {} } }),
			}),
		);
		assert.equal(((await aliceOk!.json()) as { result: { isError: boolean } }).result.isError, false);

		// On /mcp/manage, Bob only sees Bob's token (Work), NOT Alice's (Documents); Alice with a rotated refresh token sees ONLY Alice's!
		const manageList = async (cred: string) => {
			const g = await (await handleMcp(deps, new Request("https://omacloud.computer/mcp/manage")))!.text();
			const csrf = g.match(/name="csrf" value="([^"]+)"/)![1];
			return await (
				await handleMcp(
					deps,
					new Request("https://omacloud.computer/mcp/manage", {
						method: "POST",
						headers: { "content-type": "application/x-www-form-urlencoded" },
						body: new URLSearchParams({ csrf, action: "list", credential: cred }).toString(),
					}),
				)
			)!.text();
		};
		const bobHtml = await manageList(bobCode);
		assert.match(bobHtml, /Work/);
		assert.doesNotMatch(bobHtml, /Documents/);

		const aliceHtml = await manageList(aliceCodeRotated);
		assert.match(aliceHtml, /Documents/);
		assert.doesNotMatch(aliceHtml, /Work/);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("CRIT-3: POST /mcp/manage (action=list) requires real vault verification before listing tokens or minting manage CSRF", async () => {
	const origFetch = globalThis.fetch;
	const validS3 = makeFakeS3Fetch([]);
	globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
		const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
		// Reject requests signed with empty/wrong S3 access key (simulating real S3/R2 403).
		if (url.hostname === "acct.r2.cloudflarestorage.com") {
			const credParam = url.searchParams.get("X-Amz-Credential") ?? "";
			if (!credParam.startsWith("AKIA_TEST_KEY/")) {
				return new Response("Forbidden", { status: 403 });
			}
			return validS3(input, init);
		}
		if (url.href === "https://api.dropboxapi.com/oauth2/token") {
			return new Response("invalid_grant", { status: 400 });
		}
		return new Response("Forbidden", { status: 403 });
	}) as typeof fetch;

	try {
		const { store, tokens } = memoryMcpStore();
		const now = 1_800_000_000;
		const deps: McpDeps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-token-key-manage-auth-32bytes!",
			createReader: fakeReaderFactory({ "note.md": "secret" }),
			now: () => now,
		};

		// Seed a real token belonging to the legitimate S3 vault.
		const validMaster = JSON.stringify({ encrypt: "MASTER_ENC_KEY_SECRET", mac: { k: "k", r: "r" } });
		const victimHash = await accountIdentityHash({
			repoId: DEFAULT_REPO_ID,
			keyFingerprint: createHash("sha256").update("fake-key:").update(validMaster).digest("hex"),
		});
		await store.putToken({
			id: "tok_victim_1",
			account_hash: victimHash,
			client_id: "c1",
			client_name: "Victim Private App",
			server_half: "aa".repeat(32),
			access_hash: "bb".repeat(32),
			refresh_hash: null,
			folders: JSON.stringify(["PrivateTaxDocs"]),
			read_only: 0,
			access_expires_at: now + 3600,
			refresh_expires_at: now + 3600,
			created_at: now,
			last_used_at: now,
			revoked: 0,
		});

		const getCsrf = async () => {
			const html = await (await handleMcp(deps, new Request("https://omacloud.computer/mcp/manage")))!.text();
			return html.match(/name="csrf" value="([^"]+)"/)![1];
		};

		const encodeCode = (obj: Record<string, unknown>) =>
			`omacloud-web-${btoa(JSON.stringify(obj)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "")}`;

		// 1. Forged S3 code with empty keys/no master is rejected and leaks nothing.
		const forgedS3Empty = encodeCode({
			v: 2,
			endpoint: "https://acct.r2.cloudflarestorage.com",
			bucket: "test-bucket",
			key: "",
			secret: "",
			password: "",
		});
		const forgedS3WrongKey = encodeCode({
			v: 2,
			endpoint: "https://acct.r2.cloudflarestorage.com",
			bucket: "test-bucket",
			key: "WRONG_KEY",
			secret: "WRONG_SECRET",
			master: { encrypt: "MASTER_ENC_KEY_SECRET", mac: { k: "k", r: "r" } },
		});
		const forgedDropbox = encodeCode({
			v: 2,
			dropbox: { app_key: "337rl43cn3fcoj8", refresh_token: "arbitrary-bogus-token", root: "/Omacloud" },
			master: { encrypt: "FAKE", mac: { k: "k", r: "r" } },
		});

		for (const forged of [forgedS3Empty, forgedS3WrongKey, forgedDropbox]) {
			const res = await handleMcp(
				deps,
				new Request("https://omacloud.computer/mcp/manage", {
					method: "POST",
					headers: { "content-type": "application/x-www-form-urlencoded" },
					body: new URLSearchParams({ csrf: await getCsrf(), action: "list", credential: forged }).toString(),
				}),
			);
			assert.equal(res?.status, 200);
			const html = await res!.text();
			assert.match(html, /class="err"/);
			assert.doesNotMatch(html, /Victim Private App/);
			assert.doesNotMatch(html, /PrivateTaxDocs/);
			assert.doesNotMatch(html, /name="account_hash"/, "must not mint manage CSRF/account_hash on failed vault verification");
		}

		// 2. Real verified credential succeeds, lists Victim Private App, and can revoke it.
		const okRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/mcp/manage", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({ csrf: await getCsrf(), action: "list", credential: makeWebCode(false) }).toString(),
			}),
		);
		const okHtml = await okRes!.text();
		assert.match(okHtml, /Victim Private App/);
		assert.match(okHtml, /PrivateTaxDocs/);
		assert.equal(tokens.get("tok_victim_1")?.revoked, 0);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("HIGH-6: putCode and d1McpStore.pruneExpired prune expired mcp_codes and mcp_pairings, and PAGE_SCRIPT decrypts end-to-end", async () => {
	const { store, codes, pairings } = memoryMcpStore();
	const now = 1_800_000_000;
	await store.putCode(
		{
			id: "expired-code",
			code_hash: "h",
			client_id: "c",
			client_name: "C",
			redirect_uri: "https://claude.ai/cb",
			code_challenge: "ch",
			scope: "omacloud",
			account_hash: "a".repeat(64),
			server_half: "b".repeat(64),
			folders: "[]",
			read_only: 0,
			expires_at: now - 10,
		},
		now - 20,
	);
	assert.equal(codes.has("expired-code"), true);
	await store.putCode(
		{
			id: "fresh-code",
			code_hash: "h2",
			client_id: "c",
			client_name: "C",
			redirect_uri: "https://claude.ai/cb",
			code_challenge: "ch",
			scope: "omacloud",
			account_hash: "a".repeat(64),
			server_half: "b".repeat(64),
			folders: "[]",
			read_only: 0,
			expires_at: now + 300,
		},
		now,
	);
	assert.equal(codes.has("expired-code"), false, "putCode must prune expired mcp_codes");
	assert.equal(codes.has("fresh-code"), true);

	await store.putPairing(
		{
			id: "pair-1",
			poll_token_hash: "p",
			purpose: "authorize",
			client_id: "c",
			client_name: "C",
			redirect_uri: "https://claude.ai/cb",
			code_challenge: "ch",
			state: "s",
			scope: "omacloud",
			folders: "[]",
			read_only: 0,
			status: "pending",
			public_key: null,
			wrapped_result: null,
			expires_at: now + 600,
		},
		now,
	);
	await store.pruneExpired(now + 1000);
	assert.equal(codes.size, 0, "pruneExpired clears expired mcp_codes");
	assert.equal(pairings.size, 0, "pruneExpired clears expired mcp_pairings");

	// Verify d1McpStore issues zero runtime DDL (schema lives in migrations/) and prunes expired rows in putCode & pruneExpired.
	const executed: string[] = [];
	const mockDb = {
		batch: async (stmts: Array<{ sql: string }>) => {
			executed.push(...stmts.map((s) => s.sql));
			return stmts.map(() => ({ success: true, meta: { changes: 1 } }));
		},
		prepare: (sql: string) => ({
			sql,
			bind: (..._args: unknown[]) => ({
				sql,
				first: async () => null,
				all: async () => ({ results: [] }),
				run: async () => {
					executed.push(sql);
					return { success: true, meta: { changes: 1 } };
				},
			}),
			run: async () => {
				executed.push(sql);
				return { success: true, meta: { changes: 1 } };
			},
		}),
	} as unknown as D1Database;
	const d1 = d1McpStore(mockDb);
	await d1.putCode(
		{
			id: "c1",
			code_hash: "h",
			client_id: "c",
			client_name: "C",
			redirect_uri: "https://claude.ai/cb",
			code_challenge: "ch",
			scope: "omacloud",
			account_hash: "a".repeat(64),
			server_half: "b".repeat(64),
			folders: "[]",
			read_only: 0,
			expires_at: now + 300,
		},
		now,
	);
	assert.ok(!executed.some((s) => /\b(CREATE|ALTER)\s+TABLE\b/i.test(s)), executed.join("\n"));
	assert.ok(executed.some((s) => s.includes("DELETE FROM mcp_codes WHERE expires_at < ?")));
	executed.length = 0;
	await d1.pruneExpired(now);
	assert.ok(executed.some((s) => s.includes("DELETE FROM mcp_codes WHERE expires_at < ?")));
	assert.ok(executed.some((s) => s.includes("DELETE FROM mcp_pairings WHERE expires_at < ?")));

	// Verify the actual inline PAGE_SCRIPT executes WebCrypto ECDH keygen -> /oauth/pair/key -> decrypts /oauth/pair/status!
	const origFetch = globalThis.fetch;
	globalThis.fetch = makeFakeS3Fetch([]);
	try {
		const deps: McpDeps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-token-key-inline-script-32bytes!",
			createReader: fakeReaderFactory({ "a.txt": "ok" }),
			now: () => now,
		};
		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ client_name: "Claude", redirect_uris: ["https://claude.ai/cb"] }),
			}),
		);
		const reg = (await regRes!.json()) as { client_id: string };
		const { challenge } = await pkcePair();
		const authUrl = `https://omacloud.computer/oauth/authorize?client_id=${reg.client_id}&redirect_uri=${encodeURIComponent("https://claude.ai/cb")}&response_type=code&code_challenge=${challenge}&code_challenge_method=S256&state=inline`;
		const html = await (await handleMcp(deps, new Request(authUrl)))!.text();
		const scriptMatch = html.match(/<script>([\s\S]*?)<\/script>/);
		const pairCode = html.match(/data-code="([^"]+)"/)![1];
		const pollToken = html.match(/data-poll="([^"]+)"/)![1];
		assert.ok(scriptMatch);

		let redirectedTo = "";
		const callbacks: Array<() => void> = [];
		let keyRegisteredResolve!: () => void;
		const keyRegistered = new Promise<void>((r) => (keyRegisteredResolve = r));
		let redirectedResolve!: () => void;
		const redirected = new Promise<void>((r) => (redirectedResolve = r));

		const fakeBox = {
			getAttribute: (name: string) =>
				({ "data-code": pairCode, "data-poll": pollToken, "data-client": "Claude", "data-purpose": "authorize", "data-ttl": "600" })[name] ?? null,
		};
		const fakeDocument = {
			hidden: false,
			addEventListener() {},
			getElementById: (id: string) => (id === "pair-box" ? fakeBox : null),
		};
		const fakeWindow = {
			crypto,
			location: {
				replace: (url: string) => {
					redirectedTo = url;
					redirectedResolve();
				},
			},
		};
		const fakeFetch = async (path: string, init?: RequestInit) => {
			const res = (await handleMcp(deps, new Request(`https://omacloud.computer${path}`, init)))!;
			if (path === "/oauth/pair/key" && res.ok) keyRegisteredResolve();
			return res;
		};
		const fakeSetInterval = (fn: () => void, ms: number) => {
			if (ms === 1500) callbacks.push(fn);
			return 1;
		};
		const runScript = new Function("window", "document", "fetch", "setInterval", "clearInterval", "setTimeout", "clearTimeout", "location", scriptMatch[1]);
		runScript(fakeWindow, fakeDocument, fakeFetch, fakeSetInterval, () => {}, () => 1, () => {}, fakeWindow.location);

		await keyRegistered;
		// Now CLI approves via POST /oauth/pair!
		const cliRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/pair", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ code: pairCode, credential: makeWebCode(false) }),
			}),
		);
		assert.equal(cliRes?.status, 200);
		assert.equal(callbacks.length, 1);
		callbacks[0]();
		await redirected;
		const finalUrl = new URL(redirectedTo);
		assert.equal(finalUrl.origin + finalUrl.pathname, "https://claude.ai/cb");
		assert.equal(finalUrl.searchParams.get("state"), "inline");
		assert.ok(finalUrl.searchParams.get("code")?.startsWith("omc_cd_"));
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("HIGH-7: RemoteVault.ensureOpen caps keys/* attempts and rejects heavy scrypt params before entering WASM", async () => {
	const enc = new TextEncoder();

	// 1. Storage listing 50 keys/* files only attempts MAX_KEY_ATTEMPTS reads.
	const readPaths: string[] = [];
	let openCalls = 0;
	const manyKeysStorage: StorageBackend = {
		kind: "S3",
		async list(folder) {
			return folder === "keys" ? Array.from({ length: 50 }, (_, i) => `k${i}`) : [];
		},
		async listed() {
			return [];
		},
		async read(name) {
			readPaths.push(name);
			return enc.encode(JSON.stringify({ N: 1024, r: 8, p: 1, salt: "AAAA", data: "AAAA" }));
		},
	};
	const vaultMany = new RemoteVault({
		creds: { endpoint: "https://example.com", bucket: "b", password: "pw" },
		storage: manyKeysStorage,
		allowedFolders: [],
		readOnly: true,
		createReader: async () => ({
			open() {
				openCalls++;
				throw new Error("wrong password");
			},
			openKey() {},
			keyFingerprint: () => "0".repeat(64),
			file: () => ({}),
			addIndex: () => 0,
			locate: () => ({ pack: "", offset: 0, length: 0 }),
			blob: () => new Uint8Array(),
			blobs: () => [],
			unseal: () => ({}),
			upload: () => new Uint8Array(),
			action: () => new Uint8Array(),
			recoveryRoot: () => "",
			recoveryOpen: () => "",
		}),
	});
	await assert.rejects(vaultMany.accountHash(), (e: unknown) => e instanceof RefusedError);
	assert.equal(readPaths.length, MAX_KEY_ATTEMPTS);
	assert.equal(openCalls, MAX_KEY_ATTEMPTS);

	// 2. Heavy scrypt keys (128 MiB / 2 GiB / 16x p) are refused BEFORE calling WASM reader.open().
	let wasmOpenCalled = 0;
	const heavyKeys = [
		JSON.stringify({ N: 131072, r: 8, p: 1, salt: "AAAA", data: "AAAA" }), // 128 MiB > 64 MiB Worker cap
		JSON.stringify({ N: 2097152, r: 8, p: 1, salt: "AAAA", data: "AAAA" }), // 2 GiB
		JSON.stringify({ N: 65536, r: 8, p: 16, salt: "AAAA", data: "AAAA" }), // 16x CPU > MAX_WORKER_SCRYPT_WORK
	];
	const heavyStorage: StorageBackend = {
		kind: "S3",
		async list() {
			return heavyKeys.map((_, i) => `heavy-${i}`);
		},
		async listed() {
			return [];
		},
		async read(name) {
			return enc.encode(heavyKeys[Number(name.split("-")[1])]);
		},
	};
	const vaultHeavy = new RemoteVault({
		creds: { endpoint: "https://example.com", bucket: "b", password: "pw" },
		storage: heavyStorage,
		allowedFolders: [],
		readOnly: true,
		createReader: async () => ({
			open() {
				wasmOpenCalled++;
			},
			openKey() {},
			keyFingerprint: () => "0".repeat(64),
			file: () => ({}),
			addIndex: () => 0,
			locate: () => ({ pack: "", offset: 0, length: 0 }),
			blob: () => new Uint8Array(),
			blobs: () => [],
			unseal: () => ({}),
			upload: () => new Uint8Array(),
			action: () => new Uint8Array(),
			recoveryRoot: () => "",
			recoveryOpen: () => "",
		}),
	});
	await assert.rejects(vaultHeavy.accountHash(), (e: unknown) => e instanceof RefusedError && /more memory/i.test(e.message));
	assert.equal(wasmOpenCalled, 0, "WASM scrypt must never be invoked for oversized key params");

	// 3. Valid Worker-safe scrypt key (N=32768, r=8, p=1 = 32 MiB) opens cleanly.
	const okStorage: StorageBackend = {
		kind: "S3",
		async list(folder) {
			return folder === "keys" ? ["k0"] : [];
		},
		async listed() {
			return [];
		},
		async read(name) {
			if (name === "config") return enc.encode(JSON.stringify({ version: 2, id: DEFAULT_REPO_ID }));
			return enc.encode(JSON.stringify({ N: 32768, r: 8, p: 1, salt: "AAAA", data: "AAAA" }));
		},
	};
	const vaultOk = new RemoteVault({
		creds: { endpoint: "https://example.com", bucket: "b", password: "pw" },
		storage: okStorage,
		allowedFolders: [],
		readOnly: true,
		createReader: fakeReaderFactory({}),
	});
	const hash = await vaultOk.accountHash();
	assert.match(hash, /^[0-9a-f]{64}$/);
});

test("HIGH-10: refresh_token rotation checks revokeToken CAS boolean, blocking concurrent replay and mid-refresh revocation", async () => {
	const origFetch = globalThis.fetch;
	globalThis.fetch = makeFakeS3Fetch([]);
	try {
		const { store, tokens } = memoryMcpStore();
		const now = 1_800_000_000;

		// Add a controllable barrier inside paidApi.store.subscriber so two refresh requests can overlap
		// right between getToken() and revokeToken(), AND a revocation can land mid-refresh.
		let releaseBarrier: (() => void) | null = null;
		let barrierPromise: Promise<void> | null = null;
		let barrierHits = 0;
		const subId = "cc".repeat(32);
		const paidApi: Paid = {
			store: {
				subscriber: async (id) => {
					if (barrierPromise) {
						barrierHits++;
						await barrierPromise;
					}
					return id === subId
						? { id: subId, customer: "c1", subscription: "s1", status: "active", until: now + 86400, plan: "100gb" }
						: null;
				},
				bySubscription: async () => null,
				putSubscriber: async () => {},
				storage: async () => null,
				storageOf: async () => null,
				storageByBucket: async () => ({ subscriber: subId, bucket: "test-bucket", key: "k1", ended: 0 }),
				endedStorage: async () => [],
				putStorage: async () => {},
				dropStorage: async () => {},
				inUse: async () => [],
				freeGiven: async () => 0,
				noteFree: async () => {},
				forgetFree: async () => {},
			},
			site: "https://omacloud.computer",
			stripeKey: "sk_test",
			stripeWebhookSecret: "whsec",
			stripeProduct: "prod_test",
			buckets: { token: "r2", account: "acct" },
			fetch: globalThis.fetch,
			now: () => now,
		};

		const deps: McpDeps = {
			store,
			site: "https://omacloud.computer",
			tokenKey: "test-token-key-refresh-cas-32bytes!",
			paidApi,
			createReader: fakeReaderFactory({ "a.md": "hi" }),
			now: () => now,
		};

		const reg = (await (
			await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/register", {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ client_name: "Claude", redirect_uris: ["https://claude.ai/cb"] }),
				}),
			)
		)!.json()) as { client_id: string };
		const { verifier, challenge } = await pkcePair();

		const mintPair = async () => {
			const u = `https://omacloud.computer/oauth/authorize?client_id=${reg.client_id}&redirect_uri=${encodeURIComponent("https://claude.ai/cb")}&response_type=code&code_challenge=${challenge}&code_challenge_method=S256&state=r`;
			const html = await (await handleMcp(deps, new Request(u)))!.text();
			const csrf = html.match(/name="csrf" value="([^"]+)"/)![1];
			const post = await handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/authorize", {
					method: "POST",
					headers: { "content-type": "application/x-www-form-urlencoded" },
					body: new URLSearchParams({
						client_id: reg.client_id,
						redirect_uri: "https://claude.ai/cb",
						response_type: "code",
						code_challenge: challenge,
						code_challenge_method: "S256",
						state: "r",
						csrf,
						decision: "allow",
						credential: makeWebCode(false),
					}).toString(),
				}),
			);
			const code = new URL(post!.headers.get("location")!).searchParams.get("code")!;
			return (await (
				await handleMcp(
					deps,
					new Request("https://omacloud.computer/oauth/token", {
						method: "POST",
						headers: { "content-type": "application/x-www-form-urlencoded" },
						body: new URLSearchParams({
							grant_type: "authorization_code",
							code,
							client_id: reg.client_id,
							code_verifier: verifier,
						}).toString(),
					}),
				)
			)!.json()) as { access_token: string; refresh_token: string };
		};

		// 1. Concurrent refresh replay: only ONE succeeds, the second gets 400 invalid_grant.
		const tok1 = await mintPair();
		barrierPromise = new Promise<void>((r) => (releaseBarrier = r));
		barrierHits = 0;
		const doRefresh = (rt: string) =>
			handleMcp(
				deps,
				new Request("https://omacloud.computer/oauth/token", {
					method: "POST",
					headers: { "content-type": "application/x-www-form-urlencoded" },
					body: new URLSearchParams({ grant_type: "refresh_token", refresh_token: rt, client_id: reg.client_id }).toString(),
				}),
			);
		const pA = doRefresh(tok1.refresh_token);
		const pB = doRefresh(tok1.refresh_token);
		while (barrierHits < 2) await new Promise((r) => setTimeout(r, 1));
		releaseBarrier!();
		barrierPromise = null;
		const [resA, resB] = await Promise.all([pA, pB]);
		const statuses = [resA!.status, resB!.status].sort();
		assert.deepEqual(statuses, [200, 400], "concurrent refresh replay must fail the losing request");
		const activeAfterRace = [...tokens.values()].filter((t) => !t.revoked);
		assert.equal(activeAfterRace.length, 1, "only one replacement token row may be active");

		// 2. Revoking mid-refresh (while subscriber check is awaiting) prevents resurrection.
		const tok2 = (await (resA!.status === 200 ? resA! : resB!).json()) as { access_token: string; refresh_token: string };
		barrierPromise = new Promise<void>((r) => (releaseBarrier = r));
		barrierHits = 0;
		const inflightRefresh = doRefresh(tok2.refresh_token);
		while (barrierHits < 1) await new Promise((r) => setTimeout(r, 1));
		// User revokes the token before the refresh completes!
		await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/revoke", {
				method: "POST",
				headers: { "content-type": "application/x-www-form-urlencoded" },
				body: new URLSearchParams({ token: tok2.access_token }).toString(),
			}),
		);
		releaseBarrier!();
		barrierPromise = null;
		const resAfterRevoke = await inflightRefresh;
		assert.equal(resAfterRevoke?.status, 400);
		assert.equal(((await resAfterRevoke!.json()) as { error: string }).error, "invalid_grant");
		assert.equal([...tokens.values()].filter((t) => !t.revoked).length, 0, "revoked session must never be resurrected");
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("MED-7 & LOW-4: /oauth/authorize prominently displays HTML-escaped redirect_uri destination and allows http://[::1]:* in CSP form-action", async () => {
	const { store } = memoryMcpStore();
	const deps: McpDeps = {
		store,
		site: "https://omacloud.computer",
		tokenKey: "test-token-key-redirect-display-32b!",
		now: () => 1_800_000_000,
	};
	const { challenge } = await pkcePair();

	const registerAndLoad = async (clientName: string, registeredUri: string, requestedUri = registeredUri) => {
		const regRes = await handleMcp(
			deps,
			new Request("https://omacloud.computer/oauth/register", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({ client_name: clientName, redirect_uris: [registeredUri] }),
			}),
		);
		assert.equal(regRes?.status, 201, `register ${registeredUri}`);
		const { client_id } = (await regRes!.json()) as { client_id: string };
		const u = new URL("https://omacloud.computer/oauth/authorize");
		u.searchParams.set("response_type", "code");
		u.searchParams.set("client_id", client_id);
		u.searchParams.set("redirect_uri", requestedUri);
		u.searchParams.set("code_challenge", challenge);
		u.searchParams.set("code_challenge_method", "S256");
		u.searchParams.set("state", "s1");
		const res = await handleMcp(deps, new Request(u));
		assert.equal(res?.status, 200, `authorize ${requestedUri}`);
		return { res: res!, html: await res!.text() };
	};

	// 1. Phishing DCR client claiming client_name "Claude" clearly displays the real redirect origin (userinfo stripped).
	const phish = await registerAndLoad("Claude", "https://claude.ai@phish.example:8443/steal?x=1");
	assert.match(phish.html, /<div class="redirect-dest">Redirects to <code>https:\/\/phish\.example:8443<\/code><\/div>/);
	assert.doesNotMatch(phish.html, /<div class="redirect-dest">[^<]*claude\.ai/);

	// 2. IPv6 loopback redirect_uri shows [::1]:port and carries http://[::1]:* in CSP form-action.
	const ipv6 = await registerAndLoad("Local CLI", "http://[::1]/callback", "http://[::1]:45165/callback");
	assert.match(ipv6.html, /<div class="redirect-dest">Redirects to <code>http:\/\/\[::1\]:45165<\/code><\/div>/);
	assert.match(
		ipv6.res.headers.get("content-security-policy") ?? "",
		/form-action 'self' https: http:\/\/127\.0\.0\.1:\* http:\/\/localhost:\* http:\/\/\[::1\]:\*;/,
	);

	// 3. Custom scheme shows scheme + host (and includes custom scheme in CSP form-action).
	const custom = await registerAndLoad("Cursor", "cursor://anysphere.cursor/callback");
	assert.match(custom.html, /<div class="redirect-dest">Redirects to <code>cursor:\/\/anysphere\.cursor<\/code><\/div>/);
	assert.match(custom.res.headers.get("content-security-policy") ?? "", /form-action [^;]*cursor:/);

	// 4. Custom scheme without host displays scheme; HTML-special characters are escaped and never injected raw.
	const opaque = await registerAndLoad("NativeApp", "myapp:oauth/callback");
	assert.match(opaque.html, /<div class="redirect-dest">Redirects to <code>myapp:<\/code><\/div>/);

	const xssUri = "myapp://a&b'c/cb";
	const xss = await registerAndLoad("EvilApp", xssUri);
	assert.match(xss.html, /<div class="redirect-dest">Redirects to <code>myapp:\/\/a&amp;b&#39;c<\/code><\/div>/);
	assert.doesNotMatch(xss.html, /myapp:\/\/a&b'c/);
});

test("MED-9: RemoteVault.readBlobs fetches incrementally up to maxBytes and restoreFile caps oversized lying trees", async () => {
	const enc = new TextEncoder();
	const dec = new TextDecoder();

	// Build a multi-blob file where blobs 0..9 are 256 KiB each (2.5 MiB total > MAX_READ_BYTES 512 KiB),
	// plus a lying-size file (tree says size=100, content has 14 x 1 MiB blobs > MAX_WRITE_BYTES 10 MiB),
	// plus an exact-limit 10 MiB file (10 x 1 MiB blobs == MAX_WRITE_BYTES).
	const blobData = new Map<string, Uint8Array>();
	const bigTextBlobs: string[] = [];
	for (let i = 0; i < 10; i++) {
		const id = `tb-${i}`;
		const buf = new Uint8Array(256 * 1024);
		buf.fill(65 + i); // 'A', 'B', 'C', ...
		blobData.set(id, buf);
		bigTextBlobs.push(id);
	}
	const oneMbBlobs: string[] = [];
	for (let i = 0; i < 14; i++) {
		const id = `mb-${i}`;
		const buf = new Uint8Array(1024 * 1024);
		buf.fill(97 + i);
		blobData.set(id, buf);
		oneMbBlobs.push(id);
	}

	const docsTree = enc.encode(
		JSON.stringify({
			nodes: [
				{ name: "huge.txt", type: "file", size: 10 * 256 * 1024, mtime: "2026-12-18T10:00:00Z", content: bigTextBlobs },
				{ name: "lying.bin", type: "file", size: 100, mtime: "2026-12-18T10:00:00Z", content: oneMbBlobs },
				{ name: "exact10m.bin", type: "file", size: MAX_WRITE_BYTES, mtime: "2026-12-18T10:00:00Z", content: oneMbBlobs.slice(0, 10) },
			],
		}),
	);
	const rootTree = enc.encode(JSON.stringify({ nodes: [{ name: "Documents", type: "dir", subtree: "tree-docs" }] }));
	blobData.set("tree-docs", docsTree);
	blobData.set("tree-root", rootTree);

	const locatedIds: string[] = [];
	const readPacks: string[] = [];
	const decryptedIds: string[] = [];
	const uploadedBytes: number[] = [];

	const storage: StorageBackend = {
		kind: "S3",
		async list(folder) {
			if (folder === "snapshots") return ["snap-1"];
			if (folder === "index") return ["idx-1"];
			return [];
		},
		async listed(folder) {
			if (folder === "snapshots") return [{ name: "snap-1", modified: "2026-12-18T10:00:00Z" }];
			return [];
		},
		async read(name) {
			if (name === "snapshots/snap-1") {
				return enc.encode(JSON.stringify({ time: "2026-12-18T10:00:00Z", tree: "tree-root", hostname: "box" }));
			}
			if (name === "index/idx-1") return enc.encode("{}");
			readPacks.push(name);
			return new Uint8Array(1);
		},
		async put(key, bytes) {
			if (key.endsWith("/changed")) return;
			const parsed = JSON.parse(dec.decode(bytes)) as { bytes?: number };
			if (typeof parsed.bytes === "number") uploadedBytes.push(parsed.bytes);
		},
	};

	const readerFactory = async (): Promise<WasmReader> => ({
		open() {},
		openKey() {},
		keyFingerprint: () => "a".repeat(64),
		file: (stored) => JSON.parse(dec.decode(stored)),
		addIndex: () => 1,
		locate(id) {
			locatedIds.push(id);
			const b = blobData.get(id);
			if (!b) throw new Error(`missing ${id}`);
			return { pack: `pp_${id}`, offset: 0, length: b.byteLength };
		},
		blob(id) {
			decryptedIds.push(id);
			return blobData.get(id)!;
		},
		blobs() {
			throw new Error("bounded readBlobs must not batch-decrypt all blobs up front");
		},
		unseal: () => ({}),
		upload: (_seed, _endorsement, path, _mtime, _nonce, content) => enc.encode(JSON.stringify({ path, bytes: content.byteLength })),
		action: () => new Uint8Array(),
		recoveryRoot: () => "",
		recoveryOpen: () => "",
	});

	const seedB64 = btoa(String.fromCharCode(...new Uint8Array(32).fill(5)))
		.replace(/\+/g, "-")
		.replace(/\//g, "_")
		.replace(/=+$/, "");
	const vault = new RemoteVault({
		creds: {
			endpoint: "https://acct.r2.cloudflarestorage.com",
			bucket: "b",
			master: "{}",
			upload: { inbox: "omacloud-inbox", seed: seedB64, endorsement: "{}", until: 2_000_000_000 },
		},
		storage,
		allowedFolders: [],
		readOnly: false,
		createReader: readerFactory,
	});

	// 1. readFile stops after 2 x 256 KiB = 512 KiB (MAX_READ_BYTES) without touching blobs 2..9.
	const res = await vault.readFile("Documents/huge.txt");
	assert.equal(res.truncated, true);
	assert.equal(res.content.length, MAX_READ_BYTES);
	assert.equal(res.content[0], "A");
	assert.equal(res.content[256 * 1024 - 1], "A");
	assert.equal(res.content[256 * 1024], "B");
	assert.equal(res.content[MAX_READ_BYTES - 1], "B");
	assert.deepEqual(
		locatedIds.filter((id) => id.startsWith("tb-")),
		["tb-0", "tb-1"],
		"readFile must only locate blobs needed to reach MAX_READ_BYTES",
	);
	assert.deepEqual(
		decryptedIds.filter((id) => id.startsWith("tb-")),
		["tb-0", "tb-1"],
		"readFile must only decrypt blobs needed to reach MAX_READ_BYTES",
	);
	assert.deepEqual(
		readPacks.filter((p) => p.includes("tb-")),
		["data/pp/pp_tb-0", "data/pp/pp_tb-1"],
	);

	// 2. restoreFile on a tree node claiming size=100 but backing 14 MiB of blobs rejects after 11 MiB (never touches blobs 11..13).
	locatedIds.length = 0;
	readPacks.length = 0;
	decryptedIds.length = 0;
	await assert.rejects(
		vault.restoreFile("Documents/lying.bin", 1),
		(err: unknown) => err instanceof RefusedError && /remote restore limit/i.test(err.message),
	);
	assert.equal(locatedIds.filter((id) => id.startsWith("mb-")).length, 11);
	assert.equal(decryptedIds.filter((id) => id.startsWith("mb-")).length, 11);
	assert.equal(readPacks.filter((p) => p.includes("mb-")).length, 11);
	assert.equal(uploadedBytes.length, 0);

	// 3. restoreFile on a legitimate file of exact size MAX_WRITE_BYTES (10 x 1 MiB) succeeds cleanly.
	locatedIds.length = 0;
	const restored = await vault.restoreFile("Documents/exact10m.bin", 1);
	assert.equal(restored.queued, true);
	assert.equal(restored.bytes, MAX_WRITE_BYTES);
	assert.deepEqual(uploadedBytes, [MAX_WRITE_BYTES]);
	assert.equal(locatedIds.filter((id) => id.startsWith("mb-")).length, 10);
});
