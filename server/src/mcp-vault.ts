// Remote R2 / Dropbox / Google Drive / S3 vault access for hosted MCP on Cloudflare Workers.
// Instantiates a fresh omacloud_web.wasm Reader per request so decrypted keys and indexes
// are strictly isolated in memory and never shared across users.

// @ts-ignore: plain JS bounded response reader shared with the browser reader
import { ByteBudget, ByteLimitError, MAX_INDEX_BYTES, MAX_INDEX_TOTAL_BYTES, MAX_KEY_BYTES, MAX_LINK_BYTES, MAX_META_BYTES, MAX_TREE_BYTES, cancelBody, readResponseBytes } from "../../web/bounded.js";
// @ts-ignore: plain JS storage & vault modules shared with the browser reader
import { Dropbox } from "../../web/dropbox.js";
// @ts-ignore: plain JS storage & vault modules shared with the browser reader
import { Gdrive } from "../../web/gdrive.js";
// @ts-ignore: plain JS storage & vault modules shared with the browser reader
import { account, bytesOf, linked, pasted, recoveryCode } from "../../web/paste.js";
// @ts-ignore: plain JS WASM reader core
import { createReader } from "../../web/reader-core.js";
// @ts-ignore: plain JS storage & vault modules shared with the browser reader
import { Bucket } from "../../web/s3.js";
// @ts-ignore: plain JS vault helpers
import { allSnapshots, coalesceRanges, each, fileVersions, kindOf, newestSnapshot, recentlyDeleted } from "../../web/vault.js";
import type { Paid } from "./paid.ts";
import { paid } from "./paid.ts";
import { WASM_MODULE } from "./wasm.ts";

export interface WasmReader {
	open(password: string, keyFile: Uint8Array): void;
	openKey(master: string): void;
	keyFingerprint(): string;
	file(stored: Uint8Array): unknown;
	addIndex(stored: Uint8Array): number;
	locate(id: string): { pack: string; offset: number; length: number };
	blob(id: string, stored: Uint8Array): Uint8Array;
	blobs(items: Array<{ id: string; offset: number; length: number }>, packBytes: Uint8Array): Uint8Array[];
	unseal(seed: Uint8Array, sealed: Uint8Array): Record<string, unknown>;
	upload(seed: Uint8Array, endorsement: string, path: string, mtime: number, nonce: Uint8Array, content: Uint8Array): Uint8Array;
	action(seed: Uint8Array, endorsement: string, op: string, path: string, to: string, nonce: Uint8Array): Uint8Array;
	recoveryRoot(code: string): string;
	recoveryOpen(code: string, sealedHex: string): string;
}

interface ParsedAccount {
	endpoint?: string;
	bucket?: string;
	root?: string;
	region?: string;
	key?: string;
	secret?: string;
	password?: string;
	master?: string;
	upload?: { inbox: string; seed: Uint8Array; endorsement: string };
	dropbox?: { appKey: string; refreshToken: string; root: string };
	gdrive?: { clientId: string; clientSecret: string; refreshToken: string; root: string; tokenUrl?: string; apiUrl?: string };
}

interface Snapshot {
	name: string;
	time: string;
	tree: string;
	hostname?: string;
}

interface TreeNode {
	name: string;
	type: string;
	size?: number;
	mtime?: string;
	subtree?: string;
	content?: string[];
	where?: string;
	path?: string;
	deletedAt?: string;
	hostname?: string;
}

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

export const MAX_READ_BYTES = 512 * 1024;
export const MAX_WRITE_BYTES = 10 * 1024 * 1024;
export const MAX_KEY_ATTEMPTS = 8;
// Worker isolate headroom is 128 MiB total; cap password scrypt to 64 MiB and
// bounded cumulative work so an untrusted keys/* file cannot OOM the Worker.
export const MAX_WORKER_SCRYPT_BYTES = 64 * 1024 * 1024;
const MAX_WORKER_SCRYPT_PBKDF_BYTES = 1024 * 1024;
export const MAX_WORKER_SCRYPT_WORK = 1 << 20;
export const MAX_WORKER_SCRYPT_TOTAL_WORK = 1 << 21;
const SEARCH_BUDGET_MS = 10_000;
const SEARCH_MAX_FILE_BYTES = 256 * 1024;

function checkWorkerScryptParams(rawKey: Uint8Array): { ok: true; work: number } | { ok: false; heavy: boolean } {
	let parsed: { N?: unknown; r?: unknown; p?: unknown };
	try {
		parsed = JSON.parse(textDecoder.decode(rawKey)) as { N?: unknown; r?: unknown; p?: unknown };
	} catch {
		return { ok: false, heavy: false };
	}
	const n = parsed?.N;
	const r = parsed?.r;
	const p = parsed?.p;
	if (
		typeof n !== "number" ||
		typeof r !== "number" ||
		typeof p !== "number" ||
		!Number.isSafeInteger(n) ||
		!Number.isSafeInteger(r) ||
		!Number.isSafeInteger(p) ||
		n < 2 ||
		r < 1 ||
		p < 1
	) {
		return { ok: false, heavy: false };
	}
	if (n > 0x4000_0000 || (n & (n - 1)) !== 0) return { ok: false, heavy: false };
	const ram = 128 * n * r;
	const pbkdf = 128 * r * p;
	const work = n * r * p;
	if (
		!Number.isSafeInteger(ram) ||
		!Number.isSafeInteger(pbkdf) ||
		!Number.isSafeInteger(work) ||
		ram > MAX_WORKER_SCRYPT_BYTES ||
		pbkdf > MAX_WORKER_SCRYPT_PBKDF_BYTES ||
		work > MAX_WORKER_SCRYPT_WORK
	) {
		return { ok: false, heavy: true };
	}
	return { ok: true, work };
}

export interface SerializedUpload {
	inbox: string;
	seed: string; // base64url 32-byte Ed25519 seed
	endorsement: string; // JSON-encoded Endorsement
	until?: number;
}

export interface VaultCreds {
	endpoint?: string;
	bucket?: string;
	root?: string;
	region?: string;
	key?: string;
	secret?: string;
	password?: string;
	master?: string;
	dropbox?: { appKey: string; refreshToken: string; root: string };
	gdrive?: { clientId: string; clientSecret: string; refreshToken: string; root: string; tokenUrl?: string; apiUrl?: string };
	upload?: SerializedUpload;
}

export interface StorageReadOptions {
	maxBytes?: number;
	budget?: unknown;
	signal?: AbortSignal;
}

export interface StorageBackend {
	kind: string;
	list(folder: string): Promise<string[]>;
	listed(folder: string): Promise<Array<{ name: string; modified: string }>>;
	read(name: string, offset?: number, length?: number, opts?: StorageReadOptions): Promise<Uint8Array>;
	put?: (key: string, bytes: Uint8Array) => Promise<void>;
	coordPrefix?: () => string;
	latestHeadSnapshot?: () => Promise<string | null>;
}

export class RefusedError extends Error {
	constructor(message: string) {
		super(message);
		this.name = "RefusedError";
	}
}

export function isPublicHttpsUrl(raw: string, allowLoopback = false): URL | null {
	let url: URL;
	try {
		url = new URL(raw);
	} catch {
		return null;
	}
	if (url.username || url.password) return null;
	const host = url.hostname.toLowerCase();
	if (!host) return null;
	const isLoopback = host === "localhost" || host === "127.0.0.1" || host === "[::1]" || host.endsWith(".localhost");
	if (url.protocol === "http:") {
		return allowLoopback && isLoopback ? url : null;
	}
	if (url.protocol !== "https:") return null;
	if (isLoopback) return allowLoopback ? url : null;
	// Refuse raw IPv4 / IPv6 literals and private/internal TLDs to block SSRF.
	if (/^\d{1,3}(\.\d{1,3}){3}$/.test(host) || host.startsWith("[") || host.includes(":")) return null;
	if (
		host.endsWith(".internal") ||
		host.endsWith(".local") ||
		host.endsWith(".lan") ||
		host.endsWith(".home") ||
		host === "metadata.google.internal" ||
		!host.includes(".")
	) {
		return null;
	}
	return url;
}

function toBase64Url(bytes: Uint8Array): string {
	let bin = "";
	for (const b of bytes) bin += String.fromCharCode(b);
	return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function toHex(bytes: Uint8Array): string {
	return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function randomBytes(n: number): Uint8Array {
	const out = new Uint8Array(n);
	crypto.getRandomValues(out);
	return out;
}

export async function defaultCreateReader(): Promise<WasmReader> {
	if (!WASM_MODULE) {
		throw new Error("WASM reader is not bundled in this environment.");
	}
	const instance = await WebAssembly.instantiate(WASM_MODULE);
	return createReader(instance.exports);
}

function serializeAccount(parsed: ParsedAccount): VaultCreds {
	let upload: SerializedUpload | undefined;
	if (parsed.upload) {
		let until: number | undefined;
		try {
			const e = JSON.parse(parsed.upload.endorsement) as { until?: unknown };
			if (typeof e.until === "number") until = e.until;
		} catch {}
		upload = {
			inbox: parsed.upload.inbox,
			seed: toBase64Url(parsed.upload.seed),
			endorsement: parsed.upload.endorsement,
			...(until !== undefined ? { until } : {}),
		};
	}
	return {
		...(parsed.endpoint ? { endpoint: parsed.endpoint } : {}),
		...(parsed.bucket ? { bucket: parsed.bucket } : {}),
		...(parsed.root !== undefined ? { root: parsed.root } : {}),
		...(parsed.region ? { region: parsed.region } : {}),
		...(parsed.key ? { key: parsed.key } : {}),
		...(parsed.secret ? { secret: parsed.secret } : {}),
		...(parsed.password ? { password: parsed.password } : {}),
		...(parsed.master ? { master: parsed.master } : {}),
		...(parsed.dropbox ? { dropbox: parsed.dropbox } : {}),
		...(parsed.gdrive ? { gdrive: parsed.gdrive } : {}),
		...(upload ? { upload } : {}),
	};
}

export async function accountIdentityHash(identity: { repoId: string; keyFingerprint: string }): Promise<string> {
	const repoId = identity.repoId.trim().toLowerCase();
	const keyFingerprint = identity.keyFingerprint.trim().toLowerCase();
	if (!/^[0-9a-f]{64}$/.test(repoId) || !/^[0-9a-f]{64}$/.test(keyFingerprint)) {
		throw new RefusedError("Repository identity is incomplete or malformed.");
	}
	const digest = await crypto.subtle.digest("SHA-256", textEncoder.encode(`omacloud-mcp-account-v2:${repoId}:${keyFingerprint}`));
	return toHex(new Uint8Array(digest));
}

export interface ResolveDeps {
	paidApi?: Paid | null;
	createReader: () => Promise<WasmReader>;
	googleClientId?: string;
	googleClientSecret?: string;
	fetcher?: typeof fetch;
	allowLoopback?: boolean;
}

/**
 * Resolve any user-pasted Omacloud credential:
 * - 28-character recovery code (hosted Storage at Omacloud R2)
 * - Web link (`https://omacloud.computer/#link=...` from `omacloud web link` / Open on a Phone)
 * - Web / MCP code (`omacloud-web-...` from `omacloud web code` or `omacloud mcp code`)
 * - Restic export snippet (`omacloud export`)
 */
export async function resolveUserCredential(rawInput: string, deps: ResolveDeps): Promise<VaultCreds> {
	const raw = rawInput.trim();
	if (!raw) throw new RefusedError("Paste an MCP code, web code, web link, or recovery code.");
	if (raw.length > 65_536) throw new RefusedError("Input is too large.");

	// 1. Web link (`https://.../#link=<seed>.<addr>` or `#link=<seed>.<addr>`)
	const hashIdx = raw.indexOf("#link=");
	if (hashIdx >= 0) {
		const linkInfo = linked(raw.slice(hashIdx).trim());
		if (!linkInfo) throw new RefusedError("That web link is malformed.");
		if (!isPublicHttpsUrl(linkInfo.address, deps.allowLoopback)) {
			throw new RefusedError("Web link address must be a public HTTPS URL.");
		}
		const fetcher = deps.fetcher ?? fetch;
		const res = await fetcher(linkInfo.address, { cache: "no-store" });
		if (res.status === 404 || res.status === 403) {
			await cancelBody(res);
			throw new RefusedError("That web link has expired or been closed. Make a fresh one with `omacloud web link`.");
		}
		if (!res.ok) {
			await cancelBody(res);
			throw new RefusedError(`Could not fetch web link (${res.status}).`);
		}
		let sealed: Uint8Array;
		try {
			sealed = await readResponseBytes(res, { maxBytes: MAX_LINK_BYTES, label: "Sealed web link payload" });
		} catch (err) {
			if (err instanceof ByteLimitError) throw new RefusedError("Sealed web link payload is too large.");
			throw err;
		}
		const reader = await deps.createReader();
		const said = reader.unseal(linkInfo.seed, sealed);
		const parsed = account(said);
		if (!parsed) throw new RefusedError("Web link did not contain valid storage credentials.");
		return validateRemoteCreds(serializeAccount(parsed), deps.allowLoopback);
	}

	// 2. 28-character recovery code (Storage at Omacloud hosted R2)
	const rec = recoveryCode(raw);
	if (rec) {
		if (!deps.paidApi) {
			throw new RefusedError("Recovery code sign-in requires Storage at Omacloud. For own storage, paste `omacloud web code` or `omacloud mcp code`.");
		}
		const reader = await deps.createReader();
		const rootHex = reader.recoveryRoot(rec);
		const recRes = await paid(deps.paidApi, new Request(`${deps.paidApi.site}/api/recovery/${rootHex}`));
		if (!recRes || recRes.status === 404) {
			throw new RefusedError(
				"No Storage at Omacloud account matches that recovery code. For Google Drive, Dropbox, or your own S3, use `omacloud web code` or `omacloud mcp code`.",
			);
		}
		if (!recRes.ok) throw new RefusedError(`Could not look up recovery record (${recRes.status}).`);
		const { sealed } = (await recRes.json()) as { sealed?: string };
		if (!sealed) throw new RefusedError("Recovery record is incomplete.");
		const planKey = JSON.parse(reader.recoveryOpen(rec, sealed)) as string;

		const stRes = await paid(
			deps.paidApi,
			new Request(`${deps.paidApi.site}/api/storage?usage=0`, {
				headers: { Authorization: `Bearer ${planKey}` },
			}),
		);
		if (!stRes || !stRes.ok) throw new RefusedError("Could not read hosted storage info for this account.");
		const st = (await stRes.json()) as { bucket?: string; endpoint?: string; record?: string };
		if (!st.bucket || !st.endpoint) throw new RefusedError("No hosted storage is set up on this account yet.");
		if (!st.record) throw new RefusedError("Your hosted storage key has not synced from your computer yet.");
		const keyRecord = JSON.parse(st.record) as { keys?: Record<string, string> };
		const sealedCreds = keyRecord?.keys?.[rootHex];
		if (!sealedCreds) throw new RefusedError("This recovery code cannot open the hosted storage key.");
		const parsedCreds = JSON.parse(reader.recoveryOpen(rec, sealedCreds)) as {
			access_key_id?: string;
			secret_access_key?: string;
		};
		if (!parsedCreds?.access_key_id || !parsedCreds?.secret_access_key) {
			throw new RefusedError("Hosted storage key record is not an S3 key.");
		}
		const probe = new Bucket({
			endpoint: st.endpoint,
			bucket: st.bucket,
			root: "",
			region: "auto",
			accessKeyId: parsedCreds.access_key_id,
			secretAccessKey: parsedCreds.secret_access_key,
		});
		const epochFiles = await probe.listRaw("omacloud-coordination/epochs");
		let bestEpoch: string | null = null;
		let bestNum = -1;
		for (const f of epochFiles) {
			const m = f.name.match(/^(\d+)\.json$/);
			if (m && Number(m[1]) > bestNum) {
				bestNum = Number(m[1]);
				bestEpoch = f.name;
			}
		}
		if (!bestEpoch) throw new RefusedError("No repository key record found in hosted storage.");
		const epochRec = JSON.parse(
			textDecoder.decode(await probe.readRaw(`omacloud-coordination/epochs/${bestEpoch}`, { maxBytes: MAX_META_BYTES })),
		) as {
			epoch?: number;
			keys?: Record<string, string>;
		};
		const sealedEpoch = epochRec?.keys?.[rootHex];
		if (!sealedEpoch) throw new RefusedError("This recovery code cannot open the repository key.");
		const epochSecret = JSON.parse(reader.recoveryOpen(rec, sealedEpoch)) as { key?: unknown };
		const repoRoot = (epochRec.epoch ?? 0) > 0 ? `omacloud-e${epochRec.epoch}` : "";
		return validateRemoteCreds(
			{
				endpoint: st.endpoint,
				bucket: st.bucket,
				root: repoRoot,
				region: "auto",
				key: parsedCreds.access_key_id,
				secret: parsedCreds.secret_access_key,
				master: JSON.stringify(epochSecret.key),
			},
			deps.allowLoopback,
		);
	}

	// 3. `omacloud-web-...` code or `omacloud export` restic snippet
	const parsed = pasted(raw);
	if (!parsed) {
		throw new RefusedError("Paste `omacloud mcp code`, `omacloud web code`, `omacloud web link`, or a 28-character recovery code.");
	}
	return validateRemoteCreds(serializeAccount(parsed), deps.allowLoopback);
}

function validateRemoteCreds(creds: VaultCreds, allowLoopback = false): VaultCreds {
	if (!creds.master && !creds.password) {
		throw new RefusedError("Credentials contain neither repository key nor password.");
	}
	if (creds.dropbox) return creds;
	if (creds.gdrive) {
		if (creds.gdrive.apiUrl && !isPublicHttpsUrl(creds.gdrive.apiUrl, allowLoopback)) {
			throw new RefusedError("Google Drive API URL must be a public HTTPS URL.");
		}
		if (creds.gdrive.tokenUrl && !isPublicHttpsUrl(creds.gdrive.tokenUrl, allowLoopback)) {
			throw new RefusedError("Google Drive token URL must be a public HTTPS URL.");
		}
		return creds;
	}
	if (!creds.endpoint || !creds.bucket || !isPublicHttpsUrl(creds.endpoint, allowLoopback)) {
		throw new RefusedError("Storage endpoint must be a public HTTPS URL.");
	}
	return creds;
}

export function makeStorage(
	creds: VaultCreds,
	opts: { googleClientId?: string; googleClientSecret?: string; allowLoopback?: boolean } = {},
): StorageBackend {
	validateRemoteCreds(creds, opts.allowLoopback);
	if (creds.dropbox) {
		const d = new Dropbox(creds.dropbox);
		return Object.assign(d, { kind: "Dropbox" }) as unknown as StorageBackend;
	}
	if (creds.gdrive) {
		// Avoid Worker hairpin fetches to our own /google/token proxy by exchanging directly with Google.
		let { clientSecret, tokenUrl } = creds.gdrive;
		if (!clientSecret && opts.googleClientId && opts.googleClientSecret && creds.gdrive.clientId === opts.googleClientId) {
			clientSecret = opts.googleClientSecret;
			tokenUrl = "https://oauth2.googleapis.com/token";
		}
		const g = new Gdrive({ ...creds.gdrive, clientSecret, tokenUrl });
		return Object.assign(g, { kind: "Google Drive" }) as unknown as StorageBackend;
	}
	const isR2 = (creds.endpoint ?? "").includes(".r2.cloudflarestorage.com");
	const b = new Bucket({
		endpoint: creds.endpoint!,
		bucket: creds.bucket!,
		root: creds.root,
		region: creds.region || "auto",
		accessKeyId: creds.key || "",
		secretAccessKey: creds.secret || "",
	});
	return Object.assign(b, { kind: isR2 ? "Omacloud R2" : "S3" }) as unknown as StorageBackend;
}

/** Normalize and sandbox a user/tool path relative to synced root (refuses traversal, hidden segments, .omacloud). */
export function normalizePath(raw: string | undefined, { allowEmpty = false, requireInsideFolder = false } = {}): string {
	const cleaned = String(raw ?? "")
		.trim()
		.replace(/^\/+|\/+$/g, "");
	if (!cleaned) {
		if (allowEmpty) return "";
		throw new RefusedError("Path is required.");
	}
	const parts = cleaned.split("/").filter(Boolean);
	for (const seg of parts) {
		if (seg === "." || seg === ".." || seg.startsWith(".") || seg.includes("\\") || seg.includes("\0")) {
			throw new RefusedError(`Path ${JSON.stringify(raw)} is not allowed (hidden files and traversal are blocked).`);
		}
	}
	if (requireInsideFolder && parts.length < 2) {
		throw new RefusedError("Path must be inside a synced folder (e.g. 'Documents/note.md').");
	}
	return parts.join("/");
}

export function isAllowedByFolders(relPath: string, allowedFolders: string[]): boolean {
	if (!allowedFolders.length) return true;
	const norm = relPath.replace(/^\/+|\/+$/g, "");
	if (!norm) return true;
	return allowedFolders.some((f) => {
		const af = f.replace(/^\/+|\/+$/g, "");
		return norm === af || norm.startsWith(`${af}/`);
	});
}

function isUnderOrAncestorOfAllowed(relPath: string, allowedFolders: string[]): boolean {
	if (!allowedFolders.length) return true;
	const norm = relPath.replace(/^\/+|\/+$/g, "");
	if (!norm) return true;
	return allowedFolders.some((f) => {
		const af = f.replace(/^\/+|\/+$/g, "");
		return norm === af || norm.startsWith(`${af}/`) || af.startsWith(`${norm}/`);
	});
}

export class RemoteVault {
	private readonly storage: StorageBackend;
	private readonly creds: VaultCreds;
	private readonly allowedFolders: string[];
	private readonly readOnly: boolean;
	private readonly createReader: () => Promise<WasmReader>;
	private reader: WasmReader | null = null;
	private opened: Promise<void> | null = null;
	private indexesLoaded: Promise<void> | null = null;
	private cachedAccountHash: string | null = null;
	private readonly snapCache = new Map<string, Snapshot>();
	private readonly treeCache = new Map<string, TreeNode[]>();
	private allSnaps: Snapshot[] | null = null;

	constructor(opts: {
		creds: VaultCreds;
		storage: StorageBackend;
		allowedFolders: string[];
		readOnly: boolean;
		createReader: () => Promise<WasmReader>;
	}) {
		this.creds = opts.creds;
		this.storage = opts.storage;
		this.allowedFolders = opts.allowedFolders.map((f) => f.replace(/^\/+|\/+$/g, "")).filter(Boolean);
		this.readOnly = opts.readOnly;
		this.createReader = opts.createReader;
	}

	canWrite(nowSec = Math.floor(Date.now() / 1000)): boolean {
		if (this.readOnly || !this.creds.upload || !this.storage.put) return false;
		if (this.creds.upload.until !== undefined && nowSec > this.creds.upload.until) return false;
		return true;
	}

	writeStatus(nowSec = Math.floor(Date.now() / 1000)): string {
		if (this.readOnly) return "read-only";
		if (!this.storage.put) return `read-only (${this.storage.kind} has no remote inbox)`;
		if (!this.creds.upload) return "read-only (connect with `omacloud mcp code` or `omacloud web link` to enable remote writes)";
		if (this.creds.upload.until !== undefined && nowSec > this.creds.upload.until) {
			return "write endorsement expired (reconnect with a fresh `omacloud mcp code` or `omacloud web link`)";
		}
		return "read-write (queued in encrypted storage inbox; synced when a computer wakes)";
	}

	private async ensureOpen(): Promise<WasmReader> {
		if (!this.opened) {
			this.opened = (async () => {
				const reader = await this.createReader();
				if (this.creds.master) {
					reader.openKey(this.creds.master);
				} else if (this.creds.password) {
					const keys = (await this.storage.list("keys")).slice(0, MAX_KEY_ATTEMPTS);
					let ok = false;
					let sawHeavyKey = false;
					let totalWork = 0;
					for (const name of keys) {
						try {
							const rawKey = await this.storage.read(`keys/${name}`, undefined, undefined, { maxBytes: MAX_KEY_BYTES });
							const checked = checkWorkerScryptParams(rawKey);
							if (!checked.ok) {
								if (checked.heavy) sawHeavyKey = true;
								continue;
							}
							if (totalWork + checked.work > MAX_WORKER_SCRYPT_TOTAL_WORK) {
								sawHeavyKey = true;
								break;
							}
							totalWork += checked.work;
							reader.open(this.creds.password, rawKey);
							ok = true;
							break;
						} catch {}
					}
					if (!ok) {
						if (sawHeavyKey) {
							throw new RefusedError(
								"Repository key requires more memory than hosted MCP allows for password sign-in. Use `omacloud mcp approve`, `omacloud web code`, or `omacloud web link` instead.",
							);
						}
						throw new RefusedError("Repository password could not unlock storage.");
					}
				} else {
					throw new RefusedError("Credentials contain neither repository key nor password.");
				}
				this.reader = reader;
			})();
		}
		await this.opened;
		return this.reader!;
	}

	/**
	 * Cryptographically verified, per-vault account identity hash derived from
	 * the decrypted restic `config` 64-hex repository ID and the opened master
	 * key fingerprint. Unique per tenant across Dropbox, Google Drive, and S3/R2,
	 * deterministic across sessions and credential rotations.
	 */
	async accountHash(): Promise<string> {
		if (this.cachedAccountHash) return this.cachedAccountHash;
		const reader = await this.ensureOpen();
		const stored = await this.storage.read("config", undefined, undefined, { maxBytes: MAX_KEY_BYTES });
		const cfg = reader.file(stored) as { id?: unknown };
		const repoId = typeof cfg?.id === "string" ? cfg.id.trim().toLowerCase() : "";
		if (!/^[0-9a-f]{64}$/.test(repoId)) {
			throw new RefusedError("Repository config is missing a valid repository id.");
		}
		const hash = await accountIdentityHash({ repoId, keyFingerprint: reader.keyFingerprint() });
		this.cachedAccountHash = hash;
		return hash;
	}

	private async ensureIndexes(): Promise<void> {
		if (!this.indexesLoaded) {
			this.indexesLoaded = (async () => {
				const reader = await this.ensureOpen();
				const names = await this.storage.list("index");
				const budget = new ByteBudget(MAX_INDEX_TOTAL_BYTES);
				const controller = new AbortController();
				await each(
					names,
					async (name: string) => {
						try {
							const stored = await this.storage.read(`index/${name}`, undefined, undefined, {
								maxBytes: MAX_INDEX_BYTES,
								budget,
								signal: controller.signal,
							});
							reader.addIndex(stored);
						} catch (err) {
							controller.abort(err);
							throw err;
						}
					},
					4,
				);
			})();
		}
		await this.indexesLoaded;
	}

	private async readTree(id: string): Promise<TreeNode[]> {
		const cached = this.treeCache.get(id);
		if (cached) return cached;
		await this.ensureIndexes();
		const reader = await this.ensureOpen();
		const at = reader.locate(id);
		const stored = await this.storage.read(`data/${at.pack.slice(0, 2)}/${at.pack}`, at.offset, at.length, {
			maxBytes: MAX_TREE_BYTES,
		});
		const parsed = JSON.parse(textDecoder.decode(reader.blob(id, stored))) as { nodes?: TreeNode[] };
		const nodes = (parsed.nodes ?? []).filter((n) => !n.name.startsWith("."));
		this.treeCache.set(id, nodes);
		return nodes;
	}

	private async readBlobs(blobIds: string[], maxBytes?: number): Promise<Uint8Array> {
		if (!blobIds.length || (maxBytes !== undefined && maxBytes <= 0)) return new Uint8Array(0);
		await this.ensureIndexes();
		const reader = await this.ensureOpen();
		// When bounded by maxBytes, fetch and decrypt blobs incrementally in file order
		// and stop immediately once accumulated bytes reach the cap so huge files cannot
		// exhaust Worker RAM or subrequest budgets.
		if (maxBytes !== undefined) {
			const parts: Uint8Array[] = [];
			let total = 0;
			for (const id of blobIds) {
				if (total >= maxBytes) break;
				const at = reader.locate(id);
				const stored = await this.storage.read(`data/${at.pack.slice(0, 2)}/${at.pack}`, at.offset, at.length);
				const plain = reader.blob(id, stored);
				const take = Math.min(plain.byteLength, maxBytes - total);
				if (take > 0) {
					parts.push(take < plain.byteLength ? plain.slice(0, take) : plain);
					total += take;
				}
			}
			if (!parts.length) return new Uint8Array(0);
			if (parts.length === 1) return parts[0];
			const merged = new Uint8Array(total);
			let pos = 0;
			for (const p of parts) {
				merged.set(p, pos);
				pos += p.byteLength;
			}
			return merged;
		}
		const located = blobIds.map((id, i) => ({ i, id, ...reader.locate(id) }));
		const runs = coalesceRanges(located) as Array<{
			pack: string;
			offset: number;
			length: number;
			items: Array<{ i: number; id: string; offset: number; length: number }>;
		}>;
		const chunks: Uint8Array[] = new Array(blobIds.length);
		await each(
			runs,
			async (run: (typeof runs)[number]) => {
				const packBytes = await this.storage.read(`data/${run.pack.slice(0, 2)}/${run.pack}`, run.offset, run.length);
				const out = reader.blobs(run.items, packBytes);
				for (let k = 0; k < run.items.length; k++) {
					chunks[run.items[k].i] = out[k];
				}
			},
			4,
		);
		let total = 0;
		for (const c of chunks) total += c.byteLength;
		const merged = new Uint8Array(total);
		let pos = 0;
		for (const c of chunks) {
			merged.set(c, pos);
			pos += c.byteLength;
		}
		return merged;
	}

	async latest(): Promise<Snapshot> {
		const opened = this.ensureOpen().then(() => undefined);
		const decode = async (stored: Uint8Array) => (await this.ensureOpen()).file(stored) as Record<string, unknown>;
		const snap = await newestSnapshot(this.storage, decode, this.snapCache, opened);
		if (!snap) throw new RefusedError("No synced snapshots found in storage yet.");
		return snap;
	}

	private async snapshotsAll(): Promise<Snapshot[]> {
		if (this.allSnaps) return this.allSnaps;
		const reader = await this.ensureOpen();
		const loaded = (await allSnapshots(
			this.storage,
			(stored: Uint8Array) => reader.file(stored) as Record<string, unknown>,
			this.snapCache,
		)) as Snapshot[];
		this.allSnaps = loaded;
		return loaded;
	}

	private async snapshotById(snapId?: string): Promise<Snapshot> {
		if (!snapId) return this.latest();
		if (this.snapCache.has(snapId)) return this.snapCache.get(snapId)!;
		const snaps = await this.snapshotsAll();
		const hit = snaps.find((s) => s.name === snapId || s.name.startsWith(snapId));
		if (!hit) throw new RefusedError(`Snapshot ${JSON.stringify(snapId)} not found.`);
		return hit;
	}

	private async lookup(rootTree: string, relPath: string): Promise<TreeNode | null> {
		if (!relPath) return { name: "", type: "dir", subtree: rootTree };
		const parts = relPath.split("/");
		let tree = rootTree;
		for (let i = 0; i < parts.length; i++) {
			const nodes = await this.readTree(tree);
			const hit = nodes.find((n) => n.name === parts[i]);
			if (!hit) return null;
			if (i === parts.length - 1) return hit;
			if (hit.type !== "dir" || !hit.subtree) return null;
			tree = hit.subtree;
		}
		return null;
	}

	async listFiles(rawPath?: string, snapshotId?: string): Promise<Record<string, unknown>> {
		const rel = normalizePath(rawPath, { allowEmpty: true });
		if (rel && !isUnderOrAncestorOfAllowed(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the folders granted to this connection.`);
		}
		const snap = await this.snapshotById(snapshotId);
		const node = await this.lookup(snap.tree, rel);
		if (!node || node.type !== "dir" || !node.subtree) {
			throw new RefusedError(`Folder ${JSON.stringify(rel || "/")} not found.`);
		}
		const children = await this.readTree(node.subtree);
		const out: Array<Record<string, unknown>> = [];
		for (const child of children) {
			const childPath = rel ? `${rel}/${child.name}` : child.name;
			if (!isUnderOrAncestorOfAllowed(childPath, this.allowedFolders)) continue;
			out.push({
				name: child.name,
				path: childPath,
				type: child.type === "dir" ? "dir" : "file",
				...(child.type === "file" ? { size: child.size ?? 0, mtime: child.mtime ?? "" } : {}),
			});
		}
		out.sort((a, b) => {
			if (a.type !== b.type) return a.type === "dir" ? -1 : 1;
			return String(a.name).localeCompare(String(b.name));
		});
		if (!rel) {
			return {
				storage: this.storage.kind,
				synced_at: snap.time,
				last_device: snap.hostname || "",
				access: this.writeStatus(),
				folders: out,
			};
		}
		return { path: rel, items: out };
	}

	async readFile(
		rawPath: string,
		opts: { offsetLines?: number; limitLines?: number; snapshot?: string } = {},
	): Promise<{ path: string; size: number; truncated: boolean; content: string; total_lines: number }> {
		const rel = normalizePath(rawPath, { requireInsideFolder: true });
		if (!isAllowedByFolders(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the granted folders.`);
		}
		const snap = await this.snapshotById(opts.snapshot);
		const node = await this.lookup(snap.tree, rel);
		if (!node || node.type !== "file") throw new RefusedError(`File ${JSON.stringify(rel)} not found.`);
		const size = node.size ?? 0;
		const bytes = await this.readBlobs(node.content ?? [], MAX_READ_BYTES);
		if (bytes.subarray(0, 8192).includes(0)) {
			throw new RefusedError(`${rel} is a binary file (${size} bytes) and cannot be read as text.`);
		}
		const fullText = textDecoder.decode(bytes);
		const lines = fullText.split("\n");
		const start = Math.max(1, opts.offsetLines ?? 1) - 1;
		const limit = Math.min(2000, Math.max(1, opts.limitLines ?? lines.length));
		const sliced = lines.slice(start, start + limit).join("\n");
		return {
			path: rel,
			size,
			truncated: size > MAX_READ_BYTES || start + limit < lines.length,
			total_lines: lines.length,
			content: sliced,
		};
	}

	async searchFiles(
		query: string,
		opts: { folder?: string; limit?: number } = {},
	): Promise<{ matches: Array<Record<string, unknown>>; truncated: boolean }> {
		const q = String(query ?? "").trim();
		if (!q) throw new RefusedError("Search query is required.");
		const qLower = q.toLowerCase();
		const limit = Math.min(100, Math.max(1, opts.limit ?? 30));
		const rootRel = normalizePath(opts.folder, { allowEmpty: true });
		if (rootRel && !isUnderOrAncestorOfAllowed(rootRel, this.allowedFolders)) {
			throw new RefusedError(`Folder ${JSON.stringify(rootRel)} is outside the granted folders.`);
		}
		const snap = await this.latest();
		const startNode = await this.lookup(snap.tree, rootRel);
		if (!startNode || startNode.type !== "dir" || !startNode.subtree) {
			throw new RefusedError(`Folder ${JSON.stringify(rootRel || "/")} not found.`);
		}
		const deadline = Date.now() + SEARCH_BUDGET_MS;
		const matches: Array<Record<string, unknown>> = [];
		const textCandidates: Array<{ path: string; node: TreeNode }> = [];
		let truncated = false;

		// Phase 1: walk trees and match filenames immediately while collecting small text files.
		const walk = async (treeId: string, prefix: string): Promise<void> => {
			if (matches.length >= limit || Date.now() > deadline) {
				truncated = true;
				return;
			}
			const nodes = await this.readTree(treeId);
			const dirs: Array<{ id: string; path: string }> = [];
			for (const n of nodes) {
				const full = prefix ? `${prefix}/${n.name}` : n.name;
				if (!isUnderOrAncestorOfAllowed(full, this.allowedFolders)) continue;
				if (n.type === "dir" && n.subtree) {
					if (isAllowedByFolders(full, this.allowedFolders) && n.name.toLowerCase().includes(qLower) && matches.length < limit) {
						matches.push({ path: full, match: "folder" });
					}
					dirs.push({ id: n.subtree, path: full });
				} else if (n.type === "file" && isAllowedByFolders(full, this.allowedFolders)) {
					if (full.toLowerCase().includes(qLower) && matches.length < limit) {
						matches.push({ path: full, match: "filename", size: n.size ?? 0, mtime: n.mtime ?? "" });
					} else if ((n.size ?? 0) > 0 && (n.size ?? 0) <= SEARCH_MAX_FILE_BYTES && kindOf(n.name).kind === "text") {
						textCandidates.push({ path: full, node: n });
					}
				}
			}
			await each(dirs, (d: { id: string; path: string }) => walk(d.id, d.path), 4);
		};
		await walk(startNode.subtree, rootRel);

		// Phase 2: scan text file contents within remaining time budget.
		for (const cand of textCandidates) {
			if (matches.length >= limit) break;
			if (Date.now() > deadline) {
				truncated = true;
				break;
			}
			try {
				const bytes = await this.readBlobs(cand.node.content ?? [], SEARCH_MAX_FILE_BYTES);
				if (bytes.subarray(0, 4096).includes(0)) continue;
				const lines = textDecoder.decode(bytes).split("\n");
				for (let i = 0; i < lines.length; i++) {
					if (lines[i].toLowerCase().includes(qLower)) {
						matches.push({
							path: cand.path,
							match: "content",
							line: i + 1,
							snippet: lines[i].trim().slice(0, 220),
						});
						break;
					}
				}
			} catch {}
		}

		return { matches, truncated };
	}

	async versions(rawPath: string): Promise<Array<Record<string, unknown>>> {
		const rel = normalizePath(rawPath, { requireInsideFolder: true });
		if (!isAllowedByFolders(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the granted folders.`);
		}
		const snaps = await this.snapshotsAll();
		const list = (await fileVersions(snaps, (id: string) => this.readTree(id), rel.split("/"))) as Array<{
			snap: string;
			time: string;
			hostname: string;
			size: number;
			node: TreeNode;
		}>;
		return list.map((v, idx) => ({
			version: idx + 1,
			snapshot: v.snap.slice(0, 12),
			snapshot_id: v.snap,
			time: v.time,
			device: v.hostname,
			size: v.size,
		}));
	}

	async deleted(days = 30): Promise<Array<Record<string, unknown>>> {
		const clampedDays = Math.min(365, Math.max(1, Number(days) || 30));
		const snaps = await this.snapshotsAll();
		const items = (await recentlyDeleted(snaps, (id: string) => this.readTree(id), Date.now() - clampedDays * 86_400_000)) as TreeNode[];
		return items
			.filter((it) => Boolean(it.path) && isAllowedByFolders(it.path!, this.allowedFolders))
			.slice(0, 100)
			.map((it) => ({
				path: it.path,
				size: it.size ?? 0,
				deleted_at: it.deletedAt ?? "",
				device: it.hostname ?? "",
			}));
	}

	private async touchInbox(): Promise<void> {
		if (!this.storage.put || !this.creds.upload) return;
		const mark = textEncoder.encode(toHex(randomBytes(16)));
		await this.storage.put(`${this.creds.upload.inbox}/changed`, mark);
		if (this.storage.coordPrefix) {
			try {
				await this.storage.put(`${this.storage.coordPrefix()}/changed`, mark);
			} catch {}
		}
	}

	private requireWrite(): { inbox: string; seed: Uint8Array; endorsement: string } {
		if (!this.canWrite()) {
			throw new RefusedError(`Write unavailable: ${this.writeStatus()}.`);
		}
		const u = this.creds.upload!;
		return { inbox: u.inbox, seed: bytesOf(u.seed), endorsement: u.endorsement };
	}

	async writeFile(rawPath: string, content: string, opts: { base64?: boolean } = {}): Promise<Record<string, unknown>> {
		const rel = normalizePath(rawPath, { requireInsideFolder: true });
		if (!isAllowedByFolders(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the granted folders.`);
		}
		const uploader = this.requireWrite();
		let bytes: Uint8Array;
		if (opts.base64) {
			const bin = atob(content.replace(/\s+/g, ""));
			bytes = new Uint8Array(bin.length);
			for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
		} else {
			bytes = textEncoder.encode(content);
		}
		if (bytes.byteLength > MAX_WRITE_BYTES) {
			throw new RefusedError(`File is ${bytes.byteLength} bytes (limit ${MAX_WRITE_BYTES}).`);
		}
		const reader = await this.ensureOpen();
		const sealed = reader.upload(uploader.seed, uploader.endorsement, rel, Date.now(), randomBytes(16), bytes);
		await this.storage.put!(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
		await this.touchInbox();
		return {
			queued: true,
			path: rel,
			bytes: bytes.byteLength,
			note: "Encrypted and queued in storage inbox. Syncs into your Omarchy folders within ~1 minute when a computer is online.",
		};
	}

	async managePath(op: "mkdir" | "rename" | "delete", rawPath: string, rawTo?: string): Promise<Record<string, unknown>> {
		const rel = normalizePath(rawPath, { requireInsideFolder: true });
		if (!isAllowedByFolders(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the granted folders.`);
		}
		let to = "";
		if (op === "rename") {
			to = normalizePath(rawTo, { requireInsideFolder: true });
			if (!isAllowedByFolders(to, this.allowedFolders)) {
				throw new RefusedError(`Destination ${JSON.stringify(to)} is outside the granted folders.`);
			}
		}
		const uploader = this.requireWrite();
		const reader = await this.ensureOpen();
		const sealed = reader.action(uploader.seed, uploader.endorsement, op, rel, to, randomBytes(16));
		await this.storage.put!(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
		await this.touchInbox();
		return {
			queued: true,
			op,
			path: rel,
			...(to ? { to } : {}),
			note: "Encrypted action queued in storage inbox. Applied when one of your Omarchy computers syncs.",
		};
	}

	async restoreFile(rawPath: string, version: number, replace = false): Promise<Record<string, unknown>> {
		const rel = normalizePath(rawPath, { requireInsideFolder: true });
		if (!isAllowedByFolders(rel, this.allowedFolders)) {
			throw new RefusedError(`Access to ${JSON.stringify(rel)} is outside the granted folders.`);
		}
		const uploader = this.requireWrite();
		const snaps = await this.snapshotsAll();
		const list = (await fileVersions(snaps, (id: string) => this.readTree(id), rel.split("/"))) as Array<{
			snap: string;
			time: string;
			hostname: string;
			size: number;
			node: TreeNode;
		}>;
		const idx = Math.floor(version) - 1;
		if (idx < 0 || idx >= list.length) {
			throw new RefusedError(`Version ${version} not found for ${rel} (${list.length} available).`);
		}
		const target = list[idx];
		if ((target.size ?? 0) > MAX_WRITE_BYTES) {
			throw new RefusedError(`File version is ${target.size} bytes (remote restore limit ${MAX_WRITE_BYTES}).`);
		}
		const bytes = await this.readBlobs(target.node.content ?? [], MAX_WRITE_BYTES + 1);
		if (bytes.byteLength > MAX_WRITE_BYTES) {
			throw new RefusedError(`File version exceeds remote restore limit (${MAX_WRITE_BYTES} bytes).`);
		}
		let dest = rel;
		if (!replace) {
			const slash = rel.lastIndexOf("/");
			const dir = rel.slice(0, slash);
			const base = rel.slice(slash + 1);
			const dot = base.lastIndexOf(".");
			const stamp = target.time.slice(0, 10);
			const copyName = dot > 0 ? `${base.slice(0, dot)}.restored-${stamp}${base.slice(dot)}` : `${base}.restored-${stamp}`;
			dest = `${dir}/${copyName}`;
		}
		const reader = await this.ensureOpen();
		const sealed = reader.upload(uploader.seed, uploader.endorsement, dest, Date.now(), randomBytes(16), bytes);
		await this.storage.put!(`${uploader.inbox}/${toHex(randomBytes(12))}`, sealed);
		await this.touchInbox();
		return {
			queued: true,
			restored_from: rel,
			version,
			snapshot_time: target.time,
			destination: dest,
			bytes: bytes.byteLength,
			note: "Restored copy encrypted and queued in storage inbox. Appears on your Omarchy machines on next sync.",
		};
	}
}
