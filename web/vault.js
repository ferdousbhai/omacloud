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

// The newest snapshot by snapshot `time`. Storage modified timestamps do not
// track `time` after parallel copies (export, key rotation), so every listed
// snapshot is checked; unseen files are fetched before `opened` (the key) is,
// and decrypted metadata is cached by snapshot id for subsequent refreshes.
export async function newestSnapshot(storage, decode, cache, opened) {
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

export function placeFiles(name, files) {
	if (name === "photos") return files.filter((n) => (n._kind ?? kindOf(n.name).kind) === "image");
	return files;
}
