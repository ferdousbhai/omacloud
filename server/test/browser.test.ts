import assert from "node:assert/strict";
import { test } from "node:test";

// @ts-ignore: the browser page's own script, plain JavaScript
import { newestSnapshot, placeFiles } from "../../web/vault.js";

test("newestSnapshot checks every listed snapshot, even when storage order disagrees with snapshot time", async () => {
	// Reproduce parallel copy / key rotation where the truly latest snapshot
	// finished writing earlier than more than 5 older snapshots.
	const snaps: Record<string, { time: string; tree: string }> = {};
	const names: string[] = [];
	names.push("snap-latest");
	snaps["snap-latest"] = { time: "2026-12-15T12:00:00Z", tree: "tree-latest" };
	for (let i = 1; i <= 11; i++) {
		const id = `snap-old-${String(i).padStart(2, "0")}`;
		names.push(id);
		snaps[id] = { time: `2026-12-${String(i).padStart(2, "0")}T00:00:00Z`, tree: `tree-${i}` };
	}

	const reads: string[] = [];
	const storage = {
		list: async (folder: string) => {
			assert.equal(folder, "snapshots");
			return [...names];
		},
		read: async (path: string) => {
			reads.push(path);
			const id = path.slice("snapshots/".length);
			return snaps[id];
		},
	};
	const cache = new Map();
	const latest = await newestSnapshot(storage, (stored: { time: string; tree: string }) => stored, cache, Promise.resolve());

	assert.deepEqual(latest, { name: "snap-latest", time: "2026-12-15T12:00:00Z", tree: "tree-latest" });
	assert.equal(reads.length, 12);
	assert.equal(cache.size, 12);
});

test("newestSnapshot caches decrypted metadata across refreshes and evicts pruned snapshots", async () => {
	const snaps = new Map<string, { time: string; tree: string }>([
		["a", { time: "2026-12-10T10:00:00Z", tree: "ta" }],
		["b", { time: "2026-12-11T10:00:00Z", tree: "tb" }],
	]);
	const reads: string[] = [];
	let decodedCount = 0;
	const storage = {
		list: async () => [...snaps.keys()],
		read: async (path: string) => {
			reads.push(path);
			return snaps.get(path.slice("snapshots/".length));
		},
	};
	const decode = (stored: { time: string; tree: string }) => {
		decodedCount++;
		return stored;
	};
	const cache = new Map();

	const first = await newestSnapshot(storage, decode, cache, Promise.resolve());
	assert.equal(first?.name, "b");
	assert.deepEqual(reads, ["snapshots/a", "snapshots/b"]);
	assert.equal(decodedCount, 2);

	// Tidy prunes "a" and a computer pushes "c": refresh fetches only "c".
	snaps.delete("a");
	snaps.set("c", { time: "2026-12-12T10:00:00Z", tree: "tc" });
	reads.length = 0;
	decodedCount = 0;

	const second = await newestSnapshot(storage, decode, cache);
	assert.equal(second?.name, "c");
	assert.deepEqual(reads, ["snapshots/c"]);
	assert.equal(decodedCount, 1);
	assert.equal(cache.has("a"), false);
	assert.equal(cache.size, 2);
});

test("newestSnapshot awaits key unlock on empty snapshots, breaks sub-ms ties, and surfaces errors", async () => {
	const empty = { list: async () => [], read: async () => assert.fail("unexpected read") };
	await assert.rejects(
		newestSnapshot(empty, (x: unknown) => x, new Map(), Promise.reject(new Error("wrong password"))),
		/wrong password/,
	);
	assert.equal(await newestSnapshot(empty, (x: unknown) => x, new Map(), Promise.resolve()), null);

	// Sub-millisecond tie-breaking with differing timezone offsets
	const subMs = new Map([
		["earlier", { time: "2026-12-15T10:00:00.123400Z", tree: "t1" }],
		["later", { time: "2026-12-15T12:00:00.123900+02:00", tree: "t2" }],
	]);
	const tie = await newestSnapshot(
		{ list: async () => ["later", "earlier"], read: async (p: string) => subMs.get(p.slice("snapshots/".length)) },
		(x: unknown) => x,
		new Map(),
		Promise.resolve(),
	);
	assert.equal(tie?.name, "later");

	// Read error surfaces rather than falling back to cached or partial entries
	const cache = new Map();
	await assert.rejects(
		newestSnapshot(
			{
				list: async () => ["ok", "boom"],
				read: async (p: string) => {
					if (p === "snapshots/boom") throw new Error("network failed");
					return { time: "2026-12-15T10:00:00Z", tree: "t" };
				},
			},
			(x: unknown) => x,
			cache,
			Promise.resolve(),
		),
		/network failed/,
	);
	assert.equal(cache.size, 0);
});

test("placeFiles returns all files in recents without truncating at 200, and filters photos", () => {
	const files = Array.from({ length: 250 }, (_, i) => ({
		name: i % 10 === 0 ? `photo-${i}.jpg` : `doc-${i}.txt`,
		mtime: new Date(Date.UTC(2026, 0, 1) + i * 60_000).toISOString(),
	}));
	const recents = placeFiles("recents", files);
	assert.equal(recents.length, 250);
	assert.equal(recents[0].name, "photo-0.jpg");
	assert.equal(recents[249].name, "doc-249.txt");

	const photos = placeFiles("photos", files);
	assert.equal(photos.length, 25);
	assert.ok(photos.every((f: { name: string }) => f.name.endsWith(".jpg")));
});
