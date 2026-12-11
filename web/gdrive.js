// A repository kept in the person's Google Drive, read as s3.js and dropbox.js
// read theirs: listing a folder, reading a file or a range of one, and writing
// one object for an upload. Nothing loads it yet.

const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");
const FOLDER_MIME = "application/vnd.google-apps.folder";
const MULTIPART_LIMIT = 5 * 1024 * 1024;
const escapeQ = (s) => String(s).replace(/\\/g, "\\\\").replace(/'/g, "\\'");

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
		this.files = new Map();
	}

	async fetch(url, init) {
		try {
			return await fetch(url, init);
		} catch {
			throw new Error("Google Drive did not answer.");
		}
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
			if (!response.ok) throw new Error("Google Drive refused this sign-in.");
			const said = await response.json();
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
		return response.status === 401 ? run(true) : response;
	}

	async listQuery(q, fields, orderBy) {
		const out = [];
		let pageToken = "";
		while (true) {
			const params = new URLSearchParams({ q, spaces: "drive", pageSize: "1000", fields });
			if (orderBy) params.set("orderBy", orderBy);
			if (pageToken) params.set("pageToken", pageToken);
			const response = await this.authed(`${this.apiUrl}/drive/v3/files?${params}`);
			if (!response.ok) throw new Error(`Google Drive answered ${response.status}.`);
			const page = await response.json();
			out.push(...(page.files ?? []));
			if (!page.nextPageToken) break;
			pageToken = page.nextPageToken;
		}
		return out;
	}

	// Resolve a folder path from My Drive root; returns matching folder IDs (oldest first)
	// or null if missing and `create` is false.
	async folderIds(path, create = false) {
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
			const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
			const q = `(${clause}) and name = '${escapeQ(seg)}' and mimeType = '${FOLDER_MIME}' and trashed = false`;
			let found = (await this.listQuery(q, "nextPageToken,files(id)", "createdTime,id")).map((f) => f.id);
			if (!found.length) {
				if (!create) return null;
				const response = await this.authed(`${this.apiUrl}/drive/v3/files?fields=id`, {
					method: "POST",
					headers: { "Content-Type": "application/json" },
					body: JSON.stringify({ name: seg, mimeType: FOLDER_MIME, parents: [parents[0]] }),
				});
				if (!response.ok) throw new Error(`Google Drive answered ${response.status}.`);
				found = [(await response.json()).id];
			}
			this.folders.set(prefix, found);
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
	}

	// a file of the repository, or `length` bytes of it from `offset`
	async read(name, offset, length) {
		if (length === 0) return new Uint8Array(0);
		const clean = String(name).replace(/^\/+/, "");
		const headers = length !== undefined ? { Range: `bytes=${offset}-${offset + length - 1}` } : {};
		let id = await this.resolveFile(clean);
		let response = await this.authed(`${this.apiUrl}/drive/v3/files/${id}?alt=media`, { headers });
		if (response.status === 404) {
			this.files.delete(clean);
			id = await this.resolveFile(clean);
			response = await this.authed(`${this.apiUrl}/drive/v3/files/${id}?alt=media`, { headers });
		}
		if (!response.ok) throw new Error(`Google Drive answered ${response.status}.`);
		return new Uint8Array(await response.arrayBuffer());
	}

	// write an object by its whole path from My Drive root (not under the
	// repository's), as an upload goes beside the repository in omacloud-inbox
	async put(key, bytes) {
		const parts = String(key).replace(/^\/+/, "").split("/").filter(Boolean);
		const name = parts.pop();
		const dir = parts.join("/");
		const parents = await this.folderIds(dir, true);
		const clause = parents.map((id) => `'${escapeQ(id)}' in parents`).join(" or ");
		const q = `(${clause}) and name = '${escapeQ(name)}' and mimeType != '${FOLDER_MIME}' and trashed = false`;
		const existing = await this.listQuery(q, "nextPageToken,files(id)", "createdTime,id");
		const raw = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
		if (existing.length) {
			const response = await this.authed(`${this.apiUrl}/upload/drive/v3/files/${existing[0].id}?uploadType=media`, {
				method: "PATCH",
				headers: { "Content-Type": "application/octet-stream" },
				body: raw,
			});
			if (!response.ok) throw new Error(`Google Drive answered ${response.status}.`);
			return;
		}
		if (raw.length > MULTIPART_LIMIT) {
			const init = await this.authed(`${this.apiUrl}/upload/drive/v3/files?uploadType=resumable&fields=id`, {
				method: "POST",
				headers: {
					"Content-Type": "application/json; charset=UTF-8",
					"X-Upload-Content-Type": "application/octet-stream",
					"X-Upload-Content-Length": String(raw.length),
				},
				body: JSON.stringify({ name, parents: [parents[0]] }),
			});
			if (!init.ok) throw new Error(`Google Drive answered ${init.status}.`);
			const location = init.headers.get("location");
			if (!location) throw new Error("Google Drive gave no resumable upload location.");
			const uploaded = await this.fetch(location, {
				method: "PUT",
				headers: { "Content-Type": "application/octet-stream" },
				body: raw,
			});
			if (!uploaded.ok) throw new Error(`Google Drive answered ${uploaded.status}.`);
			return;
		}
		const boundary = `omacloud-${hex(crypto.getRandomValues(new Uint8Array(12)))}`;
		const meta = new TextEncoder().encode(
			`--${boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n${JSON.stringify({ name, parents: [parents[0]] })}\r\n--${boundary}\r\nContent-Type: application/octet-stream\r\n\r\n`,
		);
		const tail = new TextEncoder().encode(`\r\n--${boundary}--\r\n`);
		const body = new Uint8Array(meta.length + raw.length + tail.length);
		body.set(meta, 0);
		body.set(raw, meta.length);
		body.set(tail, meta.length + raw.length);
		const response = await this.authed(`${this.apiUrl}/upload/drive/v3/files?uploadType=multipart&fields=id`, {
			method: "POST",
			headers: { "Content-Type": `multipart/related; boundary=${boundary}` },
			body,
		});
		if (!response.ok) throw new Error(`Google Drive answered ${response.status}.`);
	}
}
