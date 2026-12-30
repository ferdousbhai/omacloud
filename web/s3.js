// The little of S3 the page needs, signed here with the browser's own crypto:
// listing a folder of the bucket, reading a file or a range of one, and
// writing one object for an upload. Each
// request is a presigned URL (the signature in the query), so it carries no
// header a browser asks the bucket's permission for first.

import {
	ByteLimitError,
	MAX_CHANGED_BYTES,
	MAX_HEAD_BYTES,
	MAX_LISTING_BYTES,
	MAX_LISTING_ENTRIES,
	MAX_LISTING_PAGES,
	MAX_META_BYTES,
	MAX_SYNCED_BYTES,
	abortError,
	cancelBody,
	effectiveReadLimit,
	readResponseBytes,
	readResponseText,
} from "./bounded.js";

const text = new TextEncoder();
const textDecoder = new TextDecoder();
const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");
// as S3 wants it: everything but unreserved characters
const encode = (s) => encodeURIComponent(s).replace(/[!'()*]/g, (c) => "%" + c.charCodeAt(0).toString(16).toUpperCase());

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

async function hmac(key, message) {
	const k = key instanceof CryptoKey ? key : await crypto.subtle.importKey("raw", key, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
	return crypto.subtle.sign("HMAC", k, text.encode(message));
}

// What an element of a listing says, its XML escapes undone.
const escapes = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };
function said(xml, element) {
	const text = xml.match(new RegExp(`<${element}>([\\s\\S]*?)</${element}>`))?.[1] ?? "";
	return text.replace(/&(amp|lt|gt|quot|apos|#(\d+)|#x([0-9a-fA-F]+));/g, (_, name, decimal, hex) =>
		decimal ? String.fromCodePoint(Number(decimal)) : hex ? String.fromCodePoint(parseInt(hex, 16)) : escapes[name],
	);
}

export class Bucket {
	// endpoint like https://<account>.r2.cloudflarestorage.com; root is the
	// repository's folder in the bucket, if it has one
	constructor({ endpoint, bucket, root, region, accessKeyId, secretAccessKey }) {
		this.endpoint = new URL(endpoint);
		this.bucket = bucket;
		this.root = (root || "").replace(/^\/+|\/+$/g, "");
		if (this.root) this.root += "/";
		this.region = region || "auto";
		this.accessKeyId = accessKeyId;
		this.secret = secretAccessKey;
		this._sigDay = "";
		this._sigKey = null;
	}

	// AWS SigV4 signing key changes only once per UTC day; reuse the imported HMAC key.
	signingKey(day) {
		if (this._sigDay === day && this._sigKey) return this._sigKey;
		this._sigDay = day;
		this._sigKey = (async () => {
			let key = text.encode("AWS4" + this.secret);
			for (const part of [day, this.region, "s3", "aws4_request"]) key = await hmac(key, part);
			return crypto.subtle.importKey("raw", key, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
		})();
		this._sigKey.catch(() => {
			if (this._sigDay === day) this._sigKey = null;
		});
		return this._sigKey;
	}

	async url(key, query = {}, method = "GET") {
		const now = new Date().toISOString().replace(/[-:]|\.\d+/g, "");
		const day = now.slice(0, 8);
		const scope = `${day}/${this.region}/s3/aws4_request`;
		const path = "/" + [this.bucket, ...key.split("/").filter(Boolean)].map(encode).join("/");
		const params = {
			...query,
			"X-Amz-Algorithm": "AWS4-HMAC-SHA256",
			"X-Amz-Credential": `${this.accessKeyId}/${scope}`,
			"X-Amz-Date": now,
			"X-Amz-Expires": "300",
			"X-Amz-SignedHeaders": "host",
		};
		const canonicalQuery = Object.keys(params)
			.sort()
			.map((k) => `${encode(k)}=${encode(params[k])}`)
			.join("&");
		const request = [method, path, canonicalQuery, `host:${this.endpoint.host}`, "", "host", "UNSIGNED-PAYLOAD"].join("\n");
		const [digestBuf, signingKey] = await Promise.all([crypto.subtle.digest("SHA-256", text.encode(request)), this.signingKey(day)]);
		const signature = hex(await hmac(signingKey, ["AWS4-HMAC-SHA256", now, scope, hex(digestBuf)].join("\n")));
		return `${this.endpoint.origin}${path}?${canonicalQuery}&X-Amz-Signature=${signature}`;
	}

	async fetch(url, init) {
		let lastErr;
		for (let attempt = 0; attempt < 3; attempt++) {
			if (init?.signal?.aborted) throw abortError(init.signal);
			if (attempt > 0) await wait(250 * 3 ** (attempt - 1) + Math.floor(Math.random() * 120));
			if (init?.signal?.aborted) throw abortError(init.signal);
			let response;
			try {
				response = await fetch(url, init);
			} catch {
				if (init?.signal?.aborted) throw abortError(init.signal);
				lastErr = new Error(
					"The bucket did not answer. Check the endpoint. Make sure that the CORS rule of the bucket lets this site read it.",
				);
				continue;
			}
			if (response.status === 401 || response.status === 403) {
				await cancelBody(response);
				throw new Error("The bucket refused this key.");
			}
			if (retryable(response.status) && attempt < 2) {
				await cancelBody(response);
				lastErr = new Error(`The bucket answered ${response.status}.`);
				continue;
			}
			if (!response.ok) {
				await cancelBody(response);
				throw new Error(`The bucket answered ${response.status}.`);
			}
			return response;
		}
		throw lastErr;
	}

	// the names directly under a folder of the repository, like "index"
	async list(folder) {
		return (await this.listed(folder)).map((file) => file.name);
	}

	// the same, each with when it was last written
	async listed(folder) {
		const prefix = `${this.root}${folder}/`;
		const names = [];
		let token;
		let pages = 0;
		let seen = 0;
		do {
			if (pages >= MAX_LISTING_PAGES) {
				throw new ByteLimitError(`S3 listing exceeded ${MAX_LISTING_PAGES}-page limit.`, {
					scope: "aggregate",
					limit: MAX_LISTING_PAGES,
					actual: pages + 1,
				});
			}
			const query = { "list-type": "2", prefix };
			if (token) query["continuation-token"] = token;
			const response = await this.fetch(await this.url("", query));
			// read as text, not with the browser's XML reader: a Worker has none
			const xml = await readResponseText(response, { maxBytes: MAX_LISTING_BYTES, label: "S3 listing" });
			pages++;
			for (const [, entry] of xml.matchAll(/<Contents>([\s\S]*?)<\/Contents>/g)) {
				seen++;
				if (seen > MAX_LISTING_ENTRIES) {
					throw new ByteLimitError(`S3 listing exceeded ${MAX_LISTING_ENTRIES}-entry limit.`, {
						scope: "aggregate",
						limit: MAX_LISTING_ENTRIES,
						actual: seen,
					});
				}
				// the folder's own marker comes back too
				const name = said(entry, "Key").slice(prefix.length);
				const modified = said(entry, "LastModified");
				if (name && !name.endsWith("/")) names.push({ name, modified });
			}
			token = said(xml.replace(/<Contents>[\s\S]*?<\/Contents>/g, ""), "NextContinuationToken") || undefined;
		} while (token);
		return names;
	}

	// write an object by its whole key in the bucket (not under the
	// repository's folder): what the page uploads goes beside the repository
	async put(key, bytes) {
		await cancelBody(await this.fetch(await this.url(key, {}, "PUT"), { method: "PUT", body: bytes }));
	}

	// List objects under any raw prefix in the bucket (relative to bucket root).
	async listRaw(prefix, startAfter, maxPages = MAX_LISTING_PAGES) {
		const clean = prefix ? `${prefix.replace(/^\/+|\/+$/g, "")}/` : "";
		const pageCap = Math.min(maxPages, MAX_LISTING_PAGES);
		const names = [];
		let token;
		let pages = 0;
		let seen = 0;
		do {
			const query = { "list-type": "2", prefix: clean };
			if (startAfter && !token) query["start-after"] = startAfter;
			if (token) query["continuation-token"] = token;
			const response = await this.fetch(await this.url("", query));
			const xml = await readResponseText(response, { maxBytes: MAX_LISTING_BYTES, label: "S3 listing" });
			for (const [, entry] of xml.matchAll(/<Contents>([\s\S]*?)<\/Contents>/g)) {
				seen++;
				if (seen > MAX_LISTING_ENTRIES) {
					throw new ByteLimitError(`S3 listing exceeded ${MAX_LISTING_ENTRIES}-entry limit.`, {
						scope: "aggregate",
						limit: MAX_LISTING_ENTRIES,
						actual: seen,
					});
				}
				const name = said(entry, "Key").slice(clean.length);
				const modified = said(entry, "LastModified");
				if (name && !name.endsWith("/")) names.push({ name, modified });
			}
			token = said(xml.replace(/<Contents>[\s\S]*?<\/Contents>/g, ""), "NextContinuationToken") || undefined;
			pages++;
		} while (token && pages < pageCap);
		return names;
	}

	// Read any raw object key in the bucket (relative to bucket root).
	async readRaw(key, opts) {
		if (opts?.budget?.tripped) throw opts.budget.tripped;
		if (opts?.signal?.aborted) throw abortError(opts.signal);
		const maxBytes = effectiveReadLimit(undefined, opts?.maxBytes, MAX_META_BYTES);
		const init = opts?.signal ? { signal: opts.signal } : undefined;
		const response = await this.fetch(await this.url(key.replace(/^\/+/, "")), init);
		return readResponseBytes(response, { maxBytes, budget: opts?.budget, signal: opts?.signal, label: key });
	}

	// Coordination folder prefix beside this repository (handles `omacloud-e<N>` rotated epoch roots).
	coordPrefix() {
		const base = this.root.replace(/\/$/, "").replace(/(^|\/)omacloud-e\d+$/, "");
		return base ? `${base}/omacloud-coordination` : "omacloud-coordination";
	}

	// Read the 32-byte coordination `changed` marker (null if absent or unreachable).
	async changedMarker() {
		try {
			const response = await this.fetch(await this.url(`${this.coordPrefix()}/changed`));
			return await readResponseText(response, { maxBytes: MAX_CHANGED_BYTES, label: "changed marker" });
		} catch {
			return null;
		}
	}

	// Fast head-first lookup: read the `h=<seq>` hint from `changed` (zero Class A
	// listings), falling back to `synced/<device>.json` + S3 `start-after` for older
	// buckets or racing pushes.
	async latestHeadSnapshot() {
		try {
			const coord = this.coordPrefix();
			const prefix = `${coord}/heads`;
			const marker = await this.changedMarker();
			const hintMatch = marker?.match(/(?:^|\s)h=(\d+)(?:\s|$)/);
			const hinted = hintMatch ? Number(hintMatch[1]) : 0;
			if (hinted > 0 && Number.isSafeInteger(hinted)) {
				const hintName = `${String(hinted).padStart(20, "0")}.json`;
				const nextName = `${String(hinted + 1).padStart(20, "0")}.json`;
				const [curRes, nextRes] = await Promise.allSettled([
					this.readRaw(`${prefix}/${hintName}`, { maxBytes: MAX_HEAD_BYTES }),
					this.readRaw(`${prefix}/${nextName}`, { maxBytes: MAX_HEAD_BYTES }),
				]);
				if (curRes.status === "fulfilled" && nextRes.status === "rejected") {
					const head = JSON.parse(textDecoder.decode(curRes.value));
					if (head?.seq === hinted && typeof head.snapshot === "string" && head.snapshot) {
						return head.snapshot;
					}
				}
			}

			let maxSynced = 0;
			try {
				const syncedEntries = (await this.listRaw(`${coord}/synced`, undefined, 1))
					.filter((e) => e.name.endsWith(".json"))
					.slice(0, 16);
				const seqs = await Promise.all(
					syncedEntries.map(async (e) => {
						try {
							const v = JSON.parse(textDecoder.decode(await this.readRaw(`${coord}/synced/${e.name}`, { maxBytes: MAX_SYNCED_BYTES })));
							return typeof v === "number" && Number.isFinite(v) ? v : 0;
						} catch {
							return 0;
						}
					}),
				);
				for (const s of seqs) if (s > maxSynced) maxSynced = s;
			} catch {}

			let latest = null;
			if (maxSynced > 0) {
				const startName = `${String(maxSynced).padStart(20, "0")}.json`;
				const newer = await this.listRaw(prefix, `${prefix}/${startName}`, 2);
				latest = highestSeqFile(newer.map((e) => e.name)) || startName;
			} else {
				const entries = await this.listRaw(prefix, undefined, 2);
				latest = highestSeqFile(entries.map((e) => e.name));
			}
			if (!latest) return null;
			const head = JSON.parse(textDecoder.decode(await this.readRaw(`${prefix}/${latest}`, { maxBytes: MAX_HEAD_BYTES })));
			return typeof head?.snapshot === "string" && head.snapshot ? head.snapshot : null;
		} catch {
			return null;
		}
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
		const init = {};
		if (length !== undefined) init.headers = { Range: `bytes=${offset}-${offset + length - 1}` };
		if (opts?.signal) init.signal = opts.signal;
		const response = await this.fetch(await this.url(this.root + name), Object.keys(init).length ? init : undefined);
		return readResponseBytes(response, { maxBytes, budget: opts?.budget, signal: opts?.signal, label: name });
	}
}
