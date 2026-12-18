// A repository kept in the person's Dropbox, read as s3.js reads a bucket:
// listing a folder, reading a file or a range of one, and writing one object
// for an upload. Omacloud's Dropbox app has no secret (it's allowed with
// PKCE), so the token a computer holds works from a page as it does there.

// Dropbox takes a call's arguments in a header, which holds ASCII only.
const header = (value) => JSON.stringify(value).replace(/[\u007f-\uffff]/g, (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`);
const textDecoder = new TextDecoder();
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

export class Dropbox {
	// root is the repository's folder in the app's folder, like /Omacloud
	constructor({ appKey, refreshToken, root }) {
		this.appKey = appKey;
		this.refreshToken = refreshToken;
		this.root = `/${(root || "").replace(/^\/+|\/+$/g, "")}`.replace(/\/$/, "");
		this.access = "";
		this.until = 0;
		this._refreshing = null;
	}

	async fetch(url, init) {
		let lastErr;
		for (let attempt = 0; attempt < 3; attempt++) {
			if (attempt > 0) await wait(250 * 3 ** (attempt - 1) + Math.floor(Math.random() * 120));
			try {
				const response = await fetch(url, init);
				if (retryable(response.status) && attempt < 2) continue;
				return response;
			} catch {
				lastErr = new Error("Dropbox did not answer.");
			}
		}
		throw lastErr;
	}

	// a short-lived token from the long-lived one, renewed a minute early
	async token() {
		if (Date.now() < this.until) return this.access;
		this._refreshing ??= (async () => {
			try {
				const response = await this.fetch("https://api.dropboxapi.com/oauth2/token", {
					method: "POST",
					body: new URLSearchParams({ grant_type: "refresh_token", refresh_token: this.refreshToken, client_id: this.appKey }),
				});
				if (!response.ok) throw new Error("Dropbox refused this sign-in. Make a new link or code on your computer.");
				const said = await response.json();
				this.access = said.access_token;
				this.until = Date.now() + ((said.expires_in ?? 3600) - 60) * 1000;
				return this.access;
			} finally {
				this._refreshing = null;
			}
		})();
		return this._refreshing;
	}

	async call(name, args) {
		const response = await this.fetch(`https://api.dropboxapi.com/2/${name}`, {
			method: "POST",
			headers: { Authorization: `Bearer ${await this.token()}`, "Content-Type": "application/json" },
			body: JSON.stringify(args),
		});
		// a folder that isn't there lists as empty; other 409 errors surface
		if (response.status === 409) {
			const err = await response.json().catch(() => null);
			if (err?.error_summary?.includes("path/not_found")) return null;
			throw new Error(`Dropbox answered 409${err?.error_summary ? `: ${err.error_summary}` : "."}`);
		}
		if (!response.ok) throw new Error(`Dropbox answered ${response.status}.`);
		return response.json();
	}

	async list(folder) {
		return (await this.listed(folder)).map((file) => file.name);
	}

	// the names directly under a folder of the repository, each with when it
	// was last written
	async listed(folder) {
		const names = [];
		let page = await this.call("files/list_folder", { path: `${this.root}/${folder}`, limit: 2000 });
		while (page) {
			for (const entry of page.entries) {
				if (entry[".tag"] === "file") names.push({ name: entry.name, modified: entry.server_modified });
			}
			page = page.has_more ? await this.call("files/list_folder/continue", { cursor: page.cursor }) : null;
		}
		return names;
	}

	// a file of the repository, or `length` bytes of it from `offset`
	async read(name, offset, length) {
		if (length === 0) return new Uint8Array(0);
		const headers = {
			Authorization: `Bearer ${await this.token()}`,
			"Dropbox-API-Arg": header({ path: `${this.root}/${name}` }),
		};
		if (length !== undefined) headers.Range = `bytes=${offset}-${offset + length - 1}`;
		const response = await this.fetch("https://content.dropboxapi.com/2/files/download", { method: "POST", headers });
		if (!response.ok) throw new Error(`Dropbox answered ${response.status}.`);
		return new Uint8Array(await response.arrayBuffer());
	}

	// write an object by its whole path in the app's folder (not under the
	// repository's): what the page uploads goes beside the repository
	async put(key, bytes) {
		const response = await this.fetch("https://content.dropboxapi.com/2/files/upload", {
			method: "POST",
			headers: {
				Authorization: `Bearer ${await this.token()}`,
				"Dropbox-API-Arg": header({ path: `/${key.replace(/^\/+/, "")}`, mode: "overwrite", mute: true }),
				"Content-Type": "application/octet-stream",
			},
			body: bytes,
		});
		if (!response.ok) throw new Error(`Dropbox answered ${response.status}.`);
	}

	// Coordination folder prefix beside this repository (handles `omacloud-e<N>` rotated epoch roots).
	coordPrefix() {
		const base = this.root.replace(/^\/+|\/+$/g, "").replace(/(^|\/)omacloud-e\d+$/, "");
		return base ? `${base}/omacloud-coordination` : "omacloud-coordination";
	}

	// Read the 32-byte coordination `changed` marker (null if absent or unreachable).
	async changedMarker() {
		try {
			const response = await this.fetch("https://content.dropboxapi.com/2/files/download", {
				method: "POST",
				headers: {
					Authorization: `Bearer ${await this.token()}`,
					"Dropbox-API-Arg": header({ path: `/${this.coordPrefix()}/changed` }),
				},
			});
			if (!response.ok) return null;
			return textDecoder.decode(new Uint8Array(await response.arrayBuffer()));
		} catch {
			return null;
		}
	}

	async latestHeadSnapshot() {
		try {
			const dir = `/${this.coordPrefix()}/heads`;
			const page = await this.call("files/list_folder", { path: dir, limit: 2000 });
			if (!page) return null;
			const names = [];
			let cur = page;
			while (cur) {
				for (const entry of cur.entries) if (entry[".tag"] === "file") names.push(entry.name);
				cur = cur.has_more ? await this.call("files/list_folder/continue", { cursor: cur.cursor }) : null;
			}
			const latest = highestSeqFile(names);
			if (!latest) return null;
			const response = await this.fetch("https://content.dropboxapi.com/2/files/download", {
				method: "POST",
				headers: {
					Authorization: `Bearer ${await this.token()}`,
					"Dropbox-API-Arg": header({ path: `${dir}/${latest}` }),
				},
			});
			if (!response.ok) return null;
			const head = JSON.parse(textDecoder.decode(new Uint8Array(await response.arrayBuffer())));
			return typeof head?.snapshot === "string" && head.snapshot ? head.snapshot : null;
		} catch {
			return null;
		}
	}
}
