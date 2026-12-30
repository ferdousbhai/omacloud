// Pure vault helpers shared by browser.js and Node tests: snapshot selection,
// place filtering, file-kind lookup, and bounded parallel reads.

import {
	ByteBudget,
	ByteLimitError,
	MAX_SNAPSHOT_BYTES,
	MAX_SNAPSHOT_TOTAL_BYTES,
	SNAPSHOT_CONCURRENCY,
} from "./bounded.js";

export { ByteBudget, ByteLimitError, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_TOTAL_BYTES, SNAPSHOT_CONCURRENCY };

// how a file can be looked at here, by its name's ending
const KINDS = {
	image: { png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif", webp: "image/webp", avif: "image/avif", svg: "image/svg+xml" },
	video: { mp4: "video/mp4", webm: "video/webm", mov: "video/quicktime" },
	audio: { mp3: "audio/mpeg", m4a: "audio/mp4", ogg: "audio/ogg", wav: "audio/wav", flac: "audio/flac" },
	pdf: { pdf: "application/pdf" },
	text: Object.fromEntries(
		"txt md json csv log toml yaml yml sh rs py js ts html css xml ini conf lua".split(" ").map((e) => [e, "text/plain"]),
	),
};

export const ending = (name) => (name.includes(".") ? name.split(".").pop().toLowerCase() : "");
export const ts = (t) => (t ? Date.parse(t) || 0 : 0);

const subMs = (t) => {
	const frac = typeof t === "string" ? t.match(/\.(\d+)/)?.[1] : "";
	return frac ? frac.slice(3, 9).padEnd(6, "0") : "000000";
};
const newer = (a, b) => {
	const da = ts(a.time);
	const db = ts(b.time);
	return da !== db ? da > db : subMs(a.time) > subMs(b.time);
};

export function kindOf(name) {
	const end = ending(name);
	for (const [kind, types] of Object.entries(KINDS)) if (Object.hasOwn(types, end)) return { kind, type: types[end] };
	return { kind: "other", type: "application/octet-stream" };
}

// a few at once: a bucket answers many small reads faster side by side
export async function each(items, work, atOnce = 8) {
	const results = new Array(items.length);
	let next = 0;
	const run = async () => {
		while (next < items.length) {
			const i = next++;
			results[i] = await work(items[i]);
		}
	};
	await Promise.all(Array.from({ length: Math.min(atOnce, items.length) }, run));
	return results;
}

async function readBoundedSnapshot(storage, name, maxBytes, budget, signal) {
	const lease = budget.lease();
	const stored = await storage.read(`snapshots/${name}`, undefined, undefined, {
		maxBytes,
		budget: lease,
		signal,
	});
	// Enforce per-snapshot and aggregate limits even for custom storage mocks
	// that ignore read options and return raw typed arrays directly.
	if (!lease.touched && ArrayBuffer.isView(stored)) {
		const size = stored.byteLength;
		if (size > maxBytes) {
			throw new ByteLimitError(`Snapshot ${name} exceeds ${maxBytes}-byte limit (${size} bytes).`, {
				scope: "response",
				limit: maxBytes,
				actual: size,
			});
		}
		if (!lease.reserve(size)) {
			throw budget.trip(
				new ByteLimitError(`Snapshots exceed aggregate ${budget.limit}-byte limit.`, {
					scope: "aggregate",
					limit: budget.limit,
					actual: budget.used + size,
				}),
			);
		}
	}
	return stored;
}

function snapshotLimits(opts = {}) {
	const maxTotalBytes = opts.maxTotalBytes ?? MAX_SNAPSHOT_TOTAL_BYTES;
	const maxSnapshotBytes = Math.min(opts.maxSnapshotBytes ?? MAX_SNAPSHOT_BYTES, maxTotalBytes);
	const concurrency = Math.max(1, opts.concurrency ?? SNAPSHOT_CONCURRENCY);
	return { maxSnapshotBytes, maxTotalBytes, concurrency };
}

// Stream, decode, and immediately discard each unseen snapshot response under
// strict per-snapshot and aggregate byte limits, aborting in-flight workers if
// any read fails or exceeds the budget.
async function loadSnapshots(storage, unseen, decode, { maxSnapshotBytes, maxTotalBytes, concurrency }) {
	if (!unseen.length) return [];
	const budget = new ByteBudget(maxTotalBytes);
	const controller = new AbortController();
	const results = new Array(unseen.length);
	let next = 0;
	let firstError = null;
	const run = async () => {
		while (next < unseen.length && !controller.signal.aborted) {
			const i = next++;
			const name = unseen[i];
			try {
				let stored = await readBoundedSnapshot(storage, name, maxSnapshotBytes, budget, controller.signal);
				const snap = { ...(await decode(stored)), name };
				stored = null;
				results[i] = snap;
			} catch (err) {
				if (!firstError) firstError = err;
				controller.abort(err);
				return;
			}
		}
	};
	await Promise.all(Array.from({ length: Math.min(concurrency, unseen.length) }, run));
	if (firstError) throw firstError;
	return results;
}

// The newest snapshot by snapshot `time`. When the storage client supports
// `latestHeadSnapshot()`, reads only that single head-referenced snapshot on
// open (10x faster than decrypting hundreds of snapshots), falling back to a
// bounded `snapshots/` scan when coordination is absent or the snapshot was pruned.
export async function newestSnapshot(storage, decode, cache, opened, opts = {}) {
	const limits = snapshotLimits(opts);
	// Attach a no-op rejection handler while async listings/reads run in parallel
	// so an early unlock failure never triggers an unhandled rejection warning.
	const openedReady = Promise.resolve(opened);
	openedReady.catch(() => {});

	if (typeof storage.latestHeadSnapshot === "function") {
		const headController = new AbortController();
		openedReady.catch((err) => headController.abort(err));
		try {
			const headId = await storage.latestHeadSnapshot();
			if (headId) {
				if (cache.has(headId)) {
					await openedReady;
					return cache.get(headId);
				}
				const headBudget = new ByteBudget(limits.maxSnapshotBytes);
				let stored = await readBoundedSnapshot(storage, headId, limits.maxSnapshotBytes, headBudget, headController.signal);
				await openedReady;
				const snap = { ...(await decode(stored)), name: headId };
				stored = null;
				cache.set(headId, snap);
				return snap;
			}
		} catch (e) {
			// Propagate key unlock failure or byte-limit refusal immediately instead of falling back.
			await openedReady;
			if (e instanceof ByteLimitError) throw e;
		}
	}
	const listPromise = (async () => {
		if (typeof storage.listed === "function") {
			const listed = await storage.listed("snapshots");
			if (listed.length > 20) {
				listed.sort((a, b) => ts(b.modified) - ts(a.modified));
				return listed.slice(0, 20).map((f) => f.name);
			}
			return listed.map((f) => f.name);
		}
		return storage.list("snapshots");
	})();
	const [names] = await Promise.all([listPromise, openedReady]);
	const present = new Set(names);
	const unseen = [...present].filter((name) => !cache.has(name));
	const decoded = await loadSnapshots(storage, unseen, decode, limits);
	for (const snap of decoded) cache.set(snap.name, snap);
	for (const name of cache.keys()) if (!present.has(name)) cache.delete(name);
	let latest = null;
	for (const name of present) {
		const snap = cache.get(name);
		if (!latest || newer(snap, latest)) latest = snap;
	}
	return latest;
}

// Lazily fetch & cache every snapshot in the repository, sorted newest-first.
// Used only on demand when the user opens Version History or Recently Deleted.
export async function allSnapshots(storage, decode, cache, opts = {}) {
	const limits = snapshotLimits(opts);
	const names = await storage.list("snapshots");
	const present = new Set(names);
	const unseen = [...present].filter((name) => !cache.has(name));
	const decoded = await loadSnapshots(storage, unseen, decode, limits);
	for (const snap of decoded) cache.set(snap.name, snap);
	for (const name of cache.keys()) if (!present.has(name)) cache.delete(name);
	const list = [...present].map((name) => cache.get(name));
	list.sort((a, b) => (newer(a, b) ? -1 : newer(b, a) ? 1 : 0));
	return list;
}

async function lookupNode(readTree, rootTree, segments) {
	let tree = rootTree;
	for (let i = 0; i < segments.length; i++) {
		const list = await readTree(tree);
		const hit = list.find((n) => n.name === segments[i]);
		if (!hit) return null;
		if (i === segments.length - 1) return hit;
		if (hit.type !== "dir" || !hit.subtree) return null;
		tree = hit.subtree;
	}
	return null;
}

// Drop pending uploads and newly created folders once they appear in the latest snapshot tree.
export async function prunePending(pending, rootTree, readTree) {
	if (!pending.length) return pending;
	const kept = [];
	for (const item of pending) {
		const segments = (item.where ? `${item.where}/${item.name}` : item.name).split("/").filter(Boolean);
		if (!segments.length) continue;
		const hit = await lookupNode(readTree, rootTree, segments);
		if (!hit || (item.type && hit.type !== item.type)) kept.push(item);
	}
	return kept;
}

const contentKey = (node) => (Array.isArray(node?.content) && node.content.length ? node.content.join(",") : "");

// Walk snapshots newest-first to collect distinct historical versions of one file path.
export async function fileVersions(snaps, readTree, segments) {
	const out = [];
	let prevKey = null;
	for (const snap of snaps) {
		const node = await lookupNode(readTree, snap.tree, segments);
		if (!node || node.type !== "file") continue;
		const key = `${contentKey(node)}|${node.size || 0}|${node.mtime || ""}`;
		if (key === prevKey) continue;
		prevKey = key;
		out.push({
			snap: snap.name,
			time: snap.time,
			hostname: snap.hostname || "",
			size: node.size || 0,
			node,
		});
	}
	return out;
}

// Diff two snapshot trees (`beforeId` -> `afterId`), skipping identical subtree IDs in O(1).
// Populates `removed` with files present in `before` and absent in `after`, and `addedContents`
// with non-empty content blob keys of files newly introduced in `after` (to suppress pure moves).
async function diffDeletedTrees(readTree, beforeId, afterId, where, top, removed, addedContents) {
	if (beforeId === afterId) return;
	const [beforeList, afterList] = await Promise.all([
		beforeId ? readTree(beforeId) : [],
		afterId ? readTree(afterId) : [],
	]);
	const beforeMap = new Map();
	for (const n of beforeList) {
		if (top && n.name === ".omacloud") continue;
		beforeMap.set(n.name, n);
	}
	const afterMap = new Map();
	for (const n of afterList) {
		if (top && n.name === ".omacloud") continue;
		afterMap.set(n.name, n);
	}
	const subdiffs = [];
	const visit = (name, b, a) => {
		const full = where ? `${where}/${name}` : name;
		const bFile = b?.type === "file" ? b : null;
		const aFile = a?.type === "file" ? a : null;
		if (bFile && !aFile) {
			removed.push({ ...bFile, where, path: full });
		} else if (aFile && !bFile && (aFile.size || 0) > 0) {
			const ck = contentKey(aFile);
			if (ck) addedContents.add(ck);
		}
		const bSub = b?.type === "dir" && b.subtree ? b.subtree : null;
		const aSub = a?.type === "dir" && a.subtree ? a.subtree : null;
		if (bSub !== aSub) subdiffs.push([bSub, aSub, full]);
	};
	for (const [name, b] of beforeMap) visit(name, b, afterMap.get(name));
	for (const [name, a] of afterMap) {
		if (!beforeMap.has(name)) visit(name, undefined, a);
	}
	if (subdiffs.length) {
		await each(subdiffs, ([bSub, aSub, full]) => diffDeletedTrees(readTree, bSub, aSub, full, false, removed, addedContents), 4);
	}
}

// Compute files deleted within the window `sinceMs` that are no longer present in the
// latest snapshot, suppressing pure renames/moves (matching non-empty content blobs in
// the same snapshot transition). `snaps` is sorted newest-first.
export async function recentlyDeleted(snaps, readTree, sinceMs = Date.now() - 30 * 86_400_000) {
	if (snaps.length < 2) return [];
	const latestTree = snaps[0].tree;
	const latestExists = new Map();
	const existsInLatest = async (path) => {
		if (latestExists.has(path)) return latestExists.get(path);
		const node = await lookupNode(readTree, latestTree, path.split("/"));
		const hit = node?.type === "file";
		latestExists.set(path, hit);
		return hit;
	};
	const gone = new Map();
	for (let i = 0; i < snaps.length - 1; i++) {
		const after = snaps[i];
		const before = snaps[i + 1];
		if (ts(after.time) < sinceMs) break;
		if (before.tree === after.tree) continue;
		const removed = [];
		const addedContents = new Set();
		await diffDeletedTrees(readTree, before.tree, after.tree, "", true, removed, addedContents);
		for (const item of removed) {
			if (gone.has(item.path)) continue;
			const ck = contentKey(item);
			if ((item.size || 0) > 0 && ck && addedContents.has(ck)) continue;
			if (await existsInLatest(item.path)) continue;
			gone.set(item.path, {
				...item,
				deletedAt: after.time,
				hostname: after.hostname || "",
			});
		}
	}
	return [...gone.values()].sort((a, b) => ts(b.deletedAt) - ts(a.deletedAt));
}

export function placeFiles(name, files) {
	if (name === "photos") return files.filter((n) => !n.name.startsWith(".") && (n._kind ?? kindOf(n.name).kind) === "image");
	return files;
}

// Coalesce adjacent/nearby blob locations within the same pack into bounded Range reads
// so multi-blob files issue a handful of HTTP Range GETs instead of one per chunk.
export function coalesceRanges(blobs, { maxGap = 64 * 1024, maxSpan = 8 * 1024 * 1024 } = {}) {
	if (!blobs.length) return [];
	const byPack = new Map();
	for (const b of blobs) {
		let list = byPack.get(b.pack);
		if (!list) {
			list = [];
			byPack.set(b.pack, list);
		}
		list.push(b);
	}
	const runs = [];
	for (const [pack, list] of byPack) {
		list.sort((a, b) => a.offset - b.offset);
		let start = list[0].offset;
		let end = list[0].offset + list[0].length;
		let group = [list[0]];
		const flush = () => {
			runs.push({
				pack,
				offset: start,
				length: end - start,
				items: group.map((b) => ({ i: b.i, id: b.id, offset: b.offset - start, length: b.length })),
			});
		};
		for (let k = 1; k < list.length; k++) {
			const cur = list[k];
			const curEnd = cur.offset + cur.length;
			const nextEnd = Math.max(end, curEnd);
			if (cur.offset - end <= maxGap && nextEnd - start <= maxSpan) {
				end = nextEnd;
				group.push(cur);
			} else {
				flush();
				start = cur.offset;
				end = curEnd;
				group = [cur];
			}
		}
		flush();
	}
	return runs;
}
