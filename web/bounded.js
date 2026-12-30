// Bounded HTTP response readers and shared aggregate byte budgets for the
// browser reader and remote MCP worker. Every limit is enforced before
// buffering: first against Content-Length (cancelling immediately if over),
// then incrementally via response.body.getReader() so chunked or lying
// responses abort mid-stream without calling unbounded response.arrayBuffer().

const textDecoder = new TextDecoder();

export const MAX_SNAPSHOT_BYTES = 512 * 1024;
export const MAX_SNAPSHOT_TOTAL_BYTES = 4 * 1024 * 1024;
export const SNAPSHOT_CONCURRENCY = 4;
export const MAX_KEY_BYTES = 64 * 1024;
export const MAX_INDEX_BYTES = 16 * 1024 * 1024;
export const MAX_INDEX_TOTAL_BYTES = 64 * 1024 * 1024;
export const MAX_TREE_BYTES = 16 * 1024 * 1024;
export const MAX_OBJECT_BYTES = 16 * 1024 * 1024;
export const MAX_RANGE_BYTES = 64 * 1024 * 1024;
export const MAX_LISTING_BYTES = 4 * 1024 * 1024;
export const MAX_LISTING_PAGES = 50;
export const MAX_LISTING_ENTRIES = 50_000;
export const MAX_META_BYTES = 1 * 1024 * 1024;
export const MAX_HEAD_BYTES = 256 * 1024;
export const MAX_SYNCED_BYTES = 4 * 1024;
export const MAX_CHANGED_BYTES = 4 * 1024;
export const MAX_LINK_BYTES = 256 * 1024;

export class ByteLimitError extends Error {
	constructor(message, { scope = "response", limit, actual } = {}) {
		super(message);
		this.name = "ByteLimitError";
		this.scope = scope;
		this.limit = limit;
		this.actual = actual;
	}
}

export class ByteBudget {
	constructor(limit) {
		if (!Number.isSafeInteger(limit) || limit < 0) {
			throw new RangeError(`Invalid byte budget limit: ${limit}`);
		}
		this.limit = limit;
		this.used = 0;
		this.tripped = null;
	}

	remaining() {
		return this.tripped ? 0 : Math.max(0, this.limit - this.used);
	}

	reserve(bytes) {
		if (this.tripped) return false;
		if (!Number.isFinite(bytes) || bytes < 0) return false;
		if (this.used + bytes > this.limit) return false;
		this.used += bytes;
		return true;
	}

	release(bytes) {
		if (!Number.isFinite(bytes) || bytes <= 0) return;
		this.used = Math.max(0, this.used - bytes);
	}

	trip(err) {
		this.tripped ??= err;
		return this.tripped;
	}

	// Per-read view sharing this aggregate budget and tracking whether the
	// storage backend accounted for the read itself.
	lease() {
		const parent = this;
		const view = {
			touched: false,
			get limit() {
				return parent.limit;
			},
			get used() {
				return parent.used;
			},
			get tripped() {
				return parent.tripped;
			},
			remaining() {
				return parent.remaining();
			},
			reserve(bytes) {
				view.touched = true;
				return parent.reserve(bytes);
			},
			release(bytes) {
				parent.release(bytes);
			},
			trip(err) {
				view.touched = true;
				return parent.trip(err);
			},
			touch() {
				view.touched = true;
			},
		};
		return view;
	}
}

export function abortError(signal) {
	if (signal?.reason instanceof Error) return signal.reason;
	const err = new Error(typeof signal?.reason === "string" && signal.reason ? signal.reason : "Request aborted.");
	err.name = "AbortError";
	return err;
}

export async function cancelBody(response) {
	try {
		await response?.body?.cancel?.();
	} catch {}
}

export function parseContentLength(headers) {
	const raw = headers?.get?.("content-length");
	if (raw == null) return null;
	const trimmed = String(raw).trim();
	if (!trimmed) return null;
	const parts = trimmed.split(",").map((p) => p.trim());
	let value = null;
	for (const part of parts) {
		if (!/^\d+$/.test(part)) return NaN;
		const n = Number(part);
		if (!Number.isSafeInteger(n)) return Infinity;
		if (value !== null && value !== n) return NaN;
		value = n;
	}
	return value;
}

export function effectiveReadLimit(length, maxBytes, defaultFull = MAX_OBJECT_BYTES, defaultRange = MAX_RANGE_BYTES) {
	if (length !== undefined) {
		if (!Number.isSafeInteger(length) || length < 0) {
			throw new RangeError(`Invalid read length: ${length}`);
		}
		const cap = maxBytes ?? defaultRange;
		if (!Number.isSafeInteger(cap) || cap < 0) {
			throw new RangeError(`Invalid maxBytes limit: ${cap}`);
		}
		if (length > cap) {
			throw new ByteLimitError(`Requested range (${length} bytes) exceeds ${cap}-byte limit.`, {
				scope: "response",
				limit: cap,
				actual: length,
			});
		}
		return length;
	}
	const limit = maxBytes ?? defaultFull;
	if (!Number.isSafeInteger(limit) || limit < 0) {
		throw new RangeError(`Invalid maxBytes limit: ${limit}`);
	}
	return limit;
}

function ownedSlice(chunk) {
	if (chunk.byteOffset === 0 && chunk.byteLength === chunk.buffer.byteLength) return chunk;
	return chunk.slice();
}

function asBytes(value) {
	if (value instanceof Uint8Array) return value;
	if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	return new Uint8Array(value);
}

export async function readResponseBytes(response, { maxBytes = MAX_OBJECT_BYTES, budget = null, signal = null, label = "Response" } = {}) {
	if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) {
		await cancelBody(response);
		throw new RangeError(`Invalid maxBytes limit: ${maxBytes}`);
	}
	budget?.touch?.();
	if (budget?.tripped) {
		await cancelBody(response);
		throw budget.tripped;
	}
	if (signal?.aborted) {
		await cancelBody(response);
		throw abortError(signal);
	}

	const contentLength = parseContentLength(response?.headers);
	if (Number.isNaN(contentLength)) {
		await cancelBody(response);
		throw new Error(`${label} has an invalid Content-Length header.`);
	}
	if (contentLength !== null && contentLength > maxBytes) {
		await cancelBody(response);
		throw new ByteLimitError(`${label} exceeds ${maxBytes}-byte limit (Content-Length: ${contentLength}).`, {
			scope: "response",
			limit: maxBytes,
			actual: contentLength,
		});
	}

	let reserved = 0;
	if (budget && contentLength !== null && contentLength > 0) {
		if (!budget.reserve(contentLength)) {
			await cancelBody(response);
			throw budget.trip(
				new ByteLimitError(`${label} exceeds aggregate ${budget.limit}-byte limit (Content-Length: ${contentLength}).`, {
					scope: "aggregate",
					limit: budget.limit,
					actual: budget.used + contentLength,
				}),
			);
		}
		reserved = contentLength;
	}

	if (response?.body && typeof response.body.getReader === "function") {
		const reader = response.body.getReader();
		const chunks = [];
		let received = 0;
		let cancelled = false;
		const cancel = async (reason) => {
			if (cancelled) return;
			cancelled = true;
			try {
				await reader.cancel(reason);
			} catch {}
		};
		const onAbort = () => {
			void cancel(signal?.reason);
		};
		signal?.addEventListener?.("abort", onAbort, { once: true });
		const abortIfNeeded = async () => {
			if (budget?.tripped) {
				await cancel(budget.tripped);
				throw budget.tripped;
			}
			if (signal?.aborted) {
				await cancel(signal.reason);
				throw abortError(signal);
			}
		};
		try {
			for (;;) {
				await abortIfNeeded();
				const { done, value } = await reader.read();
				await abortIfNeeded();
				if (done) break;
				if (!value || value.byteLength === 0) continue;
				const chunk = asBytes(value);
				const nextTotal = received + chunk.byteLength;
				if (nextTotal > maxBytes) {
					await cancel("response too large");
					throw new ByteLimitError(`${label} exceeds ${maxBytes}-byte limit.`, {
						scope: "response",
						limit: maxBytes,
						actual: nextTotal,
					});
				}
				if (budget) {
					const extra = Math.max(0, nextTotal - reserved);
					if (extra > 0) {
						if (!budget.reserve(extra)) {
							await cancel("aggregate limit exceeded");
							throw budget.trip(
								new ByteLimitError(`${label} exceeds aggregate ${budget.limit}-byte limit.`, {
									scope: "aggregate",
									limit: budget.limit,
									actual: budget.used + extra,
								}),
							);
						}
						reserved += extra;
					}
				}
				chunks.push(chunk);
				received = nextTotal;
			}
		} catch (err) {
			chunks.length = 0;
			if (budget && reserved > received) {
				budget.release(reserved - received);
				reserved = received;
			}
			await cancel(err);
			throw err;
		} finally {
			signal?.removeEventListener?.("abort", onAbort);
			try {
				reader.releaseLock();
			} catch {}
		}
		if (budget && reserved > received) {
			budget.release(reserved - received);
		}
		if (chunks.length === 0) return new Uint8Array(0);
		if (chunks.length === 1) return ownedSlice(chunks[0]);
		const out = new Uint8Array(received);
		let offset = 0;
		for (const chunk of chunks) {
			out.set(chunk, offset);
			offset += chunk.byteLength;
		}
		chunks.length = 0;
		return out;
	}

	// Standard Response with null body (empty / 204): nothing to buffer.
	if (typeof Response !== "undefined" && response instanceof Response) {
		if (budget && reserved > 0) budget.release(reserved);
		return new Uint8Array(0);
	}

	// Minimal non-Response test double without a ReadableStream body.
	if (typeof response?.arrayBuffer === "function") {
		const bytes = new Uint8Array(await response.arrayBuffer());
		if (bytes.byteLength > maxBytes) {
			if (budget && reserved > 0) budget.release(reserved);
			throw new ByteLimitError(`${label} exceeds ${maxBytes}-byte limit.`, {
				scope: "response",
				limit: maxBytes,
				actual: bytes.byteLength,
			});
		}
		if (budget) {
			const extra = Math.max(0, bytes.byteLength - reserved);
			if (extra > 0 && !budget.reserve(extra)) {
				if (reserved > 0) budget.release(reserved);
				throw budget.trip(
					new ByteLimitError(`${label} exceeds aggregate ${budget.limit}-byte limit.`, {
						scope: "aggregate",
						limit: budget.limit,
						actual: budget.used + extra,
					}),
				);
			}
			if (reserved > bytes.byteLength) budget.release(reserved - bytes.byteLength);
		}
		return ownedSlice(bytes);
	}

	if (budget && reserved > 0) budget.release(reserved);
	return new Uint8Array(0);
}

export async function readResponseText(response, opts) {
	return textDecoder.decode(await readResponseBytes(response, opts));
}

export async function readResponseJson(response, opts) {
	return JSON.parse(await readResponseText(response, opts));
}
