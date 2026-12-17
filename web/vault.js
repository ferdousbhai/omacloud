// Pure vault helpers shared by browser.js and Node tests: snapshot selection,
// place filtering, file-kind lookup, and bounded parallel reads.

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

// The newest snapshot by snapshot `time`. When the storage client supports
// `latestHeadSnapshot()`, reads only that single head-referenced snapshot on
// open (10x faster than decrypting hundreds of snapshots), falling back to a
// full `snapshots/` scan when coordination is absent or the snapshot was pruned.
export async function newestSnapshot(storage, decode, cache, opened) {
	if (typeof storage.latestHeadSnapshot === "function") {
		try {
			const headId = await storage.latestHeadSnapshot();
			if (headId) {
				if (cache.has(headId)) {
					await opened;
					return cache.get(headId);
				}
				const stored = await storage.read(`snapshots/${headId}`);
				await opened;
				const snap = { ...decode(stored), name: headId };
				cache.set(headId, snap);
				return snap;
			}
		} catch (e) {
			// If key unlock itself failed, propagate immediately instead of retrying on fallback.
			await opened;
		}
	}
	const names = await storage.list("snapshots");
	const present = new Set(names);
	const unseen = [...present].filter((name) => !cache.has(name));
	const stored = await each(unseen, (name) => storage.read(`snapshots/${name}`));
	await opened;
	const decoded = unseen.map((name, i) => ({ ...decode(stored[i]), name }));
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
export async function allSnapshots(storage, decode, cache) {
	const names = await storage.list("snapshots");
	const present = new Set(names);
	const unseen = [...present].filter((name) => !cache.has(name));
	const stored = await each(unseen, (name) => storage.read(`snapshots/${name}`));
	for (let i = 0; i < unseen.length; i++) {
		cache.set(unseen[i], { ...decode(stored[i]), name: unseen[i] });
	}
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

async function collectFilesMap(readTree, treeId, where = "", top = false, out = new Map()) {
	const list = await readTree(treeId);
	for (const n of list) {
		if (top && n.name === ".omacloud") continue;
		const full = where ? `${where}/${n.name}` : n.name;
		if (n.type === "file") {
			out.set(full, { ...n, where });
		} else if (n.type === "dir" && n.subtree) {
			await collectFilesMap(readTree, n.subtree, full, false, out);
		}
	}
	return out;
}

// Compute files deleted within the window `sinceMs` that are no longer present in the
// latest snapshot, suppressing pure renames/moves (matching non-empty content blobs in
// the same snapshot transition). `snaps` is sorted newest-first.
export async function recentlyDeleted(snaps, readTree, sinceMs = Date.now() - 30 * 86_400_000) {
	if (snaps.length < 2) return [];
	const latestFiles = await collectFilesMap(readTree, snaps[0].tree, "", true);
	const gone = new Map();
	let newerMap = latestFiles;
	for (let i = 0; i < snaps.length - 1; i++) {
		const after = snaps[i];
		const before = snaps[i + 1];
		if (ts(after.time) < sinceMs) break;
		const olderMap = await collectFilesMap(readTree, before.tree, "", true);
		// Content blobs newly introduced in `after` (for detecting pure renames/moves).
		const addedContents = new Set();
		for (const [path, node] of newerMap) {
			if (!olderMap.has(path) && (node.size || 0) > 0) {
				const ck = contentKey(node);
				if (ck) addedContents.add(ck);
			}
		}
		for (const [path, node] of olderMap) {
			if (newerMap.has(path) || latestFiles.has(path) || gone.has(path)) continue;
			const ck = contentKey(node);
			if ((node.size || 0) > 0 && ck && addedContents.has(ck)) continue;
			gone.set(path, {
				...node,
				path,
				deletedAt: after.time,
				hostname: after.hostname || "",
			});
		}
		newerMap = olderMap;
	}
	return [...gone.values()].sort((a, b) => ts(b.deletedAt) - ts(a.deletedAt));
}

export function placeFiles(name, files) {
	if (name === "photos") return files.filter((n) => !n.name.startsWith(".") && (n._kind ?? kindOf(n.name).kind) === "image");
	return files;
}
