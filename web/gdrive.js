// A repository kept in the person's Google Drive, read as s3.js and dropbox.js
// read theirs: listing a folder, and reading a file or a range of one. Nothing
// is uploaded here: an account's computers look in no inbox in Google Drive.

import {
	ByteLimitError,
	MAX_CHANGED_BYTES,
	MAX_HEAD_BYTES,
	MAX_KEY_BYTES,
	MAX_LISTING_BYTES,
	MAX_LISTING_ENTRIES,
	MAX_LISTING_PAGES,
	abortError,
	cancelBody,
	effectiveReadLimit,
	readResponseBytes,
	readResponseJson,
	readResponseText,
} from "./bounded.js";

const FOLDER_MIME = "application/vnd.google-apps.folder";
const escapeQ = (s) => String(s).replace(/\\/g, "\\\\").replace(/'/g, "\\'");
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const retryable = (status) => status === 408 || status === 429 || status >= 500;
const highestSeqFile = (names) => {
	let best = null;
	let bestSeq = -1;
	for (const name of names) {
		const m = String(name).match(/^(\d+)\.json$/);
		if (!m) continue;
		const seq = Number(m[1]);
		if (seq > bestSeq) (bestSeq = seq), (best = name);
	}
	return best;
};

export class Gdrive {
	// root is the repository's folder in My Drive, like /Omacloud or /Omacloud/omacloud-e1
	constructor({ clientId, clientSecret, refreshToken, root, apiUrl, tokenUrl }) {
		this.clientId = clientId;
		this.clientSecret = clientSecret || "";
		this.refreshToken = refreshToken;
		this.root = (root || "/Omacloud").replace(/^\/+|\/+$/g, "");
		this.apiUrl = (apiUrl || "https://www.googleapis.com").replace(/\/+$/, "");
		this.tokenUrl = tokenUrl || "https://oauth2.googleapis.com/token";
		this.access = "";
		this.until = 0;
		this.refreshing = null;
		this.folders = new Map();
		this.folderResolving = new Map();
		this.files = new Map();
		this.resolving = new Map();
		this._changedId = null;
	}

	async fetch(url, init) {
		let lastErr;
		for (let attempt = 0; attempt < 3; attempt++) {
			if (init?.signal?.aborted) throw abortError(init.signal);
			if (attempt > 0) await wait(250 * 3 ** (attempt - 1) + Math.floor(Math.random() * 120));
			if (init?.signal?.aborted) throw abortError(init.signal);
			try {
				const response = await fetch(url, init);
				if (retryable(response.status) && attempt < 2) {
					await cancelBody(response);
					continue;
				}
				return response;
			} catch {
				if (init?.signal?.aborted) throw abortError(init.signal);
				lastErr = new Error("Google Drive did not answer.");
			}
		}
		throw lastErr;
	}

	// a short-lived token from the long-lived one, renewed a minute early
	async token(force = false) {
		if (!force && Date.now() < this.until) return this.access;
		this.refreshing ??= (async () => {
			const params = new URLSearchParams({
				grant_type: "refresh_token",
				refresh_token: this.refreshToken,
				client_id: this.clientId,
			});
			if (this.clientSecret) params.set("client_secret", this.clientSecret);
			const response = await this.fetch(this.tokenUrl, { method: "POST", body: params });
			if (!response.ok) {
				await cancelBody(response);
				throw new Error("Google Drive refused this sign-in.");
			}
			const said = await readResponseJson(response, { maxBytes: MAX_KEY_BYTES, label: "Google Drive token" });
			this.access = said.access_token;
			this.until = Date.now() + ((said.expires_in ?? 3600) - 60) * 1000;
			return this.access;
		})().finally(() => {
			this.refreshing = null;
		});
		return this.refreshing;
	}

	// Authenticated request with a single retry on 401 (expired/revoked access token).
	async authed(url, init = {}) {
		const run = async (force) =>
			this.fetch(url, {
				...init,
				headers: { ...(init.headers ?? {}), Authorization: `Bearer ${await this.token(force)}` },
			});
		const response = await run(false);
		if (response.status !== 401) return response;
		await cancelBody(response);
		return run(true);
	}

	async listQuery(q, fields, orderBy) {
		const out = [];
		let pageToken = "";
		let pages = 0;
		while (true) {
			if (pages >= MAX_LISTING_PAGES) {
				throw new ByteLimitError(`Google Drive listing exceeded ${MAX_LISTING_PAGES}-page limit.`, {
					scope: "aggregate",
					limit: MAX_LISTING_PAGES,
					actual: pages + 1,
				});
			}
			const params = new URLSearchParams({ q, spaces: "drive", pageSize: "1000", fields });
			if (orderBy) params.set("orderBy", orderBy);
			if (pageToken) params.set("pageToken", pageToken);
			const response = await this.authed(`${this.apiUrl}/drive/v3/files?${params}`);
			if (!response.ok) {
				await cancelBody(response);
				throw new Error(`Google Drive answered ${response.status}.`);
			}
			const page = await readResponseJson(response, { maxBytes: MAX_LISTING_BYTES, label: "Google Drive listing" });
			pages++;
			const batch = Array.isArray(page.files) ? page.files : [];
			if (out.length + batch.length > MAX_LISTING_ENTRIES) {
				throw new ByteLimitError(`Google Drive listing exceeded ${MAX_LISTING_ENTRIES}-entry limit.`, {
					scope: "aggregate",
					limit: MAX_LISTING_ENTRIES,
					actual: out.length + batch.length,
				});
			}
			for (const file of batch) out.push(file);
			if (!page.nextPageToken) break;
			pageToken = page.nextPageToken;
		}
		return out;
	}

	// Resolve a folder path from My Drive root; returns matching folder IDs (oldest first),
	// or null if it's missing.
	async folderIds(path) {
		const segments = String(path || "")
			.split("/")
			.filter(Boolean);
		if (!segments.length) return ["root"];
		const full = segments.join("/");
		if (this.folders.has(full)) return this.folders.get(full);
		let parents = ["root"];
		let prefix = "";
		for (const seg of segments) {
			prefix = prefix ? `${prefix}/${seg}` : seg;
			if (this.folders.has(prefix)) {
				parents = this.folders.get(prefix);
				continue;
			}
			let inflight = this.folderResolving.get(prefix);
			if (!inflight) {
				const parentIds = parents;
				const key = prefix;
				inflight = (async () => {
					const clause = parentIds.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
					const q = `(${clause}) and name = '${escapeQ(seg)}' and mimeType = '${FOLDER_MIME}' and trashed = false`;
					const found = (await this.listQuery(q, "nextPageToken,files(id)", "createdTime,id")).map((f) => f.id);
					if (!found.length) return null;
					this.folders.set(key, found);
					return found;
				})().finally(() => this.folderResolving.delete(key));
				this.folderResolving.set(key, inflight);
			}
			const found = await inflight;
			if (!found) return null;
			parents = found;
		}
		return parents;
	}

	async list(folder) {
		return (await this.listed(folder)).map((file) => file.name);
	}

	// the names directly under a folder of the repository, each with when it was last written
	async listed(folder) {
		const target = [this.root, String(folder || "").replace(/^\/+|\/+$/g, "")].filter(Boolean).join("/");
		const parents = await this.folderIds(target);
		if (!parents) return [];
		const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
		const q = `(${clause}) and mimeType != '${FOLDER_MIME}' and trashed = false`;
		const files = await this.listQuery(q, "nextPageToken,files(id,name,modifiedTime)");
		const prefix = String(folder || "").replace(/^\/+|\/+$/g, "");
		const out = [];
		for (const file of files) {
			const rel = prefix ? `${prefix}/${file.name}` : file.name;
			this.files.set(rel, file.id);
			out.push({ name: file.name, modified: file.modifiedTime ?? "" });
		}
		return out;
	}

	async resolveFile(rel) {
		const clean = String(rel).replace(/^\/+/, "");
		if (this.files.has(clean)) return this.files.get(clean);
		const inflight = this.resolving.get(clean);
		if (inflight) return inflight;
		const req = (async () => {
			const parts = clean.split("/");
			const name = parts.pop();
			const dir = [this.root, ...parts].filter(Boolean).join("/");
			const parents = await this.folderIds(dir);
			if (!parents) throw new Error(`Google Drive has no ${clean}.`);
			const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
			const q = `(${clause}) and name = '${escapeQ(name)}' and mimeType != '${FOLDER_MIME}' and trashed = false`;
			const found = await this.listQuery(q, "nextPageToken,files(id)", "createdTime,id");
			if (!found.length) throw new Error(`Google Drive has no ${clean}.`);
			this.files.set(clean, found[0].id);
			return found[0].id;
		})().finally(() => this.resolving.delete(clean));
		this.resolving.set(clean, req);
		return req;
	}

	// a file of the repository, or `length` bytes of it from `offset`
	async read(name, offset, length, opts) {
		if (opts?.budget?.tripped) throw opts.budget.tripped;
		if (opts?.signal?.aborted) throw abortError(opts.signal);
		if (length === 0) {
			opts?.budget?.touch?.();
			return new Uint8Array(0);
		}
		const maxBytes = effectiveReadLimit(length, opts?.maxBytes);
		const clean = String(name).replace(/^\/+/, "");
		const headers = length !== undefined ? { Range: `bytes=${offset}-${offset + length - 1}` } : {};
		const init = opts?.signal ? { headers, signal: opts.signal } : { headers };
		let id = await this.resolveFile(clean);
		let response = await this.authed(`${this.apiUrl}/drive/v3/files/${id}?alt=media`, init);
		if (response.status === 404) {
			await cancelBody(response);
			this.files.delete(clean);
			id = await this.resolveFile(clean);
			response = await this.authed(`${this.apiUrl}/drive/v3/files/${id}?alt=media`, init);
		}
		if (!response.ok) {
			await cancelBody(response);
			throw new Error(`Google Drive answered ${response.status}.`);
		}
		return readResponseBytes(response, { maxBytes, budget: opts?.budget, signal: opts?.signal, label: name });
	}

	coordPrefix() {
		const base = this.root.replace(/(^|\/)omacloud-e\d+$/, "");
		return [base, "omacloud-coordination"].filter(Boolean).join("/");
	}

	// Read the 32-byte coordination `changed` marker (null if absent or unreachable).
	async changedMarker() {
		try {
			if (!this._changedId) {
				const parents = await this.folderIds(this.coordPrefix());
				if (!parents) return null;
				const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
				const q = `(${clause}) and name = 'changed' and mimeType != '${FOLDER_MIME}' and trashed = false`;
				const found = await this.listQuery(q, "nextPageToken,files(id)", "createdTime,id");
				if (!found.length) return null;
				this._changedId = found[0].id;
			}
			const response = await this.authed(`${this.apiUrl}/drive/v3/files/${this._changedId}?alt=media`);
			if (response.status === 404) {
				await cancelBody(response);
				this._changedId = null;
				return null;
			}
			if (!response.ok) {
				await cancelBody(response);
				return null;
			}
			return await readResponseText(response, { maxBytes: MAX_CHANGED_BYTES, label: "changed marker" });
		} catch {
			return null;
		}
	}

	async latestHeadSnapshot() {
		try {
			const dir = `${this.coordPrefix()}/heads`;
			const parents = await this.folderIds(dir);
			if (!parents) return null;
			const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
			const q = `(${clause}) and mimeType != '${FOLDER_MIME}' and trashed = false`;
			const files = await this.listQuery(q, "nextPageToken,files(id,name)");
			const latestName = highestSeqFile(files.map((f) => f.name));
			const match = latestName ? files.find((f) => f.name === latestName) : null;
			if (!match) return null;
			const response = await this.authed(`${this.apiUrl}/drive/v3/files/${match.id}?alt=media`);
			if (!response.ok) {
				await cancelBody(response);
				return null;
			}
			const head = await readResponseJson(response, { maxBytes: MAX_HEAD_BYTES, label: "head" });
			return typeof head?.snapshot === "string" && head.snapshot ? head.snapshot : null;
		} catch {
			return null;
		}
	}
}
