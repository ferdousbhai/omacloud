import assert from "node:assert/strict";
import { test } from "node:test";

// @ts-ignore: the browser page's own script, plain JavaScript
import { fileVersions, newestSnapshot, placeFiles, recentlyDeleted } from "../../web/vault.js";
// @ts-ignore: plain JavaScript S3 client
import { Bucket } from "../../web/s3.js";
// @ts-ignore: plain JavaScript session module
import { deserializeSession, serializeSession, unwrapWithPin, wrapWithPin } from "../../web/session.js";
// @ts-ignore: plain JavaScript ZIP builder
import { buildZip, crc32 } from "../../web/zip.js";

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
	// Hidden sidecar files like macOS AppleDouble `._IMG_001.jpg` are filtered out of Photos.
	const withHidden = [...files, { name: "._IMG_001.jpg", mtime: "2026-12-15T10:00:00Z" }];
	assert.equal(placeFiles("photos", withHidden).length, 25);
});

test("newestSnapshot uses fast head-first read when latestHeadSnapshot is available", async () => {
	const reads: string[] = [];
	let listCalls = 0;
	const storage = {
		latestHeadSnapshot: async () => "snap-head",
		list: async () => {
			listCalls++;
			return ["snap-1", "snap-2", "snap-head"];
		},
		read: async (path: string) => {
			reads.push(path);
			return { time: "2026-12-17T12:00:00Z", tree: "tree-head" };
		},
	};
	const cache = new Map();
	const latest = await newestSnapshot(storage, (s: unknown) => s, cache, Promise.resolve());
	assert.deepEqual(latest, { name: "snap-head", time: "2026-12-17T12:00:00Z", tree: "tree-head" });
	assert.equal(listCalls, 0);
	assert.deepEqual(reads, ["snapshots/snap-head"]);
});

test("fileVersions deduplicates unchanged snapshots and recentlyDeleted suppresses pure moves", async () => {
	const trees: Record<string, unknown[]> = {
		t1: [
			{ name: ".omacloud", type: "dir", subtree: "oma" },
			{ name: "Docs", type: "dir", subtree: "d1" },
		],
		t2: [{ name: "Docs", type: "dir", subtree: "d2" }],
		t3: [{ name: "Docs", type: "dir", subtree: "d3" }],
		oma: [{ name: "state.json", type: "file", size: 50, content: ["omablob"] }],
		d1: [
			{ name: "notes.md", type: "file", size: 10, mtime: "2026-12-10T00:00:00Z", content: ["b1"] },
			{ name: "moved.pdf", type: "file", size: 500, mtime: "2026-12-10T00:00:00Z", content: ["pdf1"] },
			{ name: "gone.txt", type: "file", size: 42, mtime: "2026-12-10T00:00:00Z", content: ["dead1"] },
		],
		d2: [
			{ name: "notes.md", type: "file", size: 10, mtime: "2026-12-10T00:00:00Z", content: ["b1"] },
			{ name: "renamed.pdf", type: "file", size: 500, mtime: "2026-12-10T00:00:00Z", content: ["pdf1"] },
		],
		d3: [
			{ name: "notes.md", type: "file", size: 22, mtime: "2026-12-15T00:00:00Z", content: ["b2"] },
			{ name: "renamed.pdf", type: "file", size: 500, mtime: "2026-12-10T00:00:00Z", content: ["pdf1"] },
		],
	};
	const readTree = async (id: string) => trees[id] ?? [];
	const snaps = [
		{ name: "s3", time: "2026-12-15T10:00:00Z", hostname: "laptop", tree: "t3" },
		{ name: "s2", time: "2026-12-12T10:00:00Z", hostname: "desktop", tree: "t2" },
		{ name: "s1", time: "2026-12-10T10:00:00Z", hostname: "laptop", tree: "t1" },
	];

	const versions = await fileVersions(snaps, readTree, ["Docs", "notes.md"]);
	assert.equal(versions.length, 2);
	assert.equal(versions[0].snap, "s3");
	assert.equal(versions[1].snap, "s2");

	const deleted = await recentlyDeleted(snaps, readTree, Date.parse("2026-12-01T00:00:00Z"));
	assert.deepEqual(
		deleted.map((d: { path: string }) => d.path),
		["Docs/gone.txt"],
	);
	assert.equal(deleted[0].hostname, "desktop");
});

test("recentlyDeleted skips unchanged subtrees, ignores recreated files, and handles deleted folders", async () => {
	const trees: Record<string, unknown[]> = {
		root1: [
			{ name: ".omacloud", type: "dir", subtree: "oma" },
			{ name: "BigUnchanged", type: "dir", subtree: "big" },
			{ name: "Work", type: "dir", subtree: "w1" },
			{ name: "OldFolder", type: "dir", subtree: "old" },
		],
		root2: [
			{ name: ".omacloud", type: "dir", subtree: "oma2" },
			{ name: "BigUnchanged", type: "dir", subtree: "big" },
			{ name: "Work", type: "dir", subtree: "w2" },
		],
		root3: [
			{ name: "BigUnchanged", type: "dir", subtree: "big" },
			{ name: "Work", type: "dir", subtree: "w3" },
		],
		big: [{ name: "huge.bin", type: "file", size: 999, content: ["big1"] }],
		w1: [
			{ name: "recreated.txt", type: "file", size: 5, mtime: "2026-12-10T00:00:00Z", content: ["r1"] },
			{ name: "moved-across.txt", type: "file", size: 20, mtime: "2026-12-10T00:00:00Z", content: ["m1"] },
		],
		w2: [{ name: "dest.txt", type: "file", size: 20, mtime: "2026-12-12T00:00:00Z", content: ["m1"] }],
		w3: [
			{ name: "dest.txt", type: "file", size: 20, mtime: "2026-12-12T00:00:00Z", content: ["m1"] },
			{ name: "recreated.txt", type: "file", size: 9, mtime: "2026-12-14T00:00:00Z", content: ["r2"] },
		],
		old: [{ name: "inside.md", type: "file", size: 12, mtime: "2026-12-10T00:00:00Z", content: ["o1"] }],
	};
	const readIds: string[] = [];
	const readTree = async (id: string) => {
		readIds.push(id);
		return trees[id] ?? [];
	};
	const snaps = [
		{ name: "s3", time: "2026-12-15T10:00:00Z", hostname: "laptop", tree: "root3" },
		{ name: "s2", time: "2026-12-12T10:00:00Z", hostname: "desktop", tree: "root2" },
		{ name: "s1", time: "2026-12-10T10:00:00Z", hostname: "laptop", tree: "root1" },
	];

	const deleted = await recentlyDeleted(snaps, readTree, Date.parse("2026-12-01T00:00:00Z"));
	assert.deepEqual(
		deleted.map((d: { path: string }) => d.path),
		["OldFolder/inside.md"],
	);
	assert.ok(!readIds.includes("big"), `unchanged subtree should not be read: ${readIds.join(", ")}`);
	assert.ok(!readIds.includes("oma") && !readIds.includes("oma2"), `.omacloud should be skipped: ${readIds.join(", ")}`);
});

test("Bucket.changedMarker reads 32-byte coordination marker and returns null when absent", async () => {
	const origFetch = globalThis.fetch;
	const seenUrls: string[] = [];
	let status = 200;
	let body = "0123456789abcdef0123456789abcdef";
	globalThis.fetch = (async (url: string | URL | Request) => {
		seenUrls.push(String(url));
		return new Response(status === 200 ? body : "NotFound", { status });
	}) as typeof fetch;
	try {
		const b = new Bucket({
			endpoint: "https://example.r2.cloudflarestorage.com",
			bucket: "my-bucket",
			root: "prefix/omacloud-e2",
			region: "auto",
			accessKeyId: "AKIA",
			secretAccessKey: "secret",
		});
		assert.equal(await b.changedMarker(), body);
		assert.match(seenUrls[0], /\/my-bucket\/prefix\/omacloud-coordination\/changed\?/);

		status = 404;
		assert.equal(await b.changedMarker(), null);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("PIN-wrapped session encrypts credentials cleanly and rejects wrong PIN", async () => {
	const seed = new Uint8Array(32).map((_, i) => i + 1);
	const found = { endpoint: "https://example.r2.cloudflarestorage.com", bucket: "b", key: "AKIA", secret: "super-secret-value", master: "{}" };
	const upload = { inbox: "omacloud-inbox", endorsement: '{"k":1}', seed };

	const wrapped = await wrapWithPin("482910", serializeSession(found, upload));
	// Zero plaintext secrets stored
	assert.ok(!wrapped.includes("super-secret-value"));
	assert.ok(!wrapped.includes("AKIA"));

	const opened = deserializeSession(await unwrapWithPin("482910", wrapped));
	assert.equal(opened?.found.secret, "super-secret-value");
	assert.deepEqual(opened?.upload?.seed, seed);

	await assert.rejects(unwrapWithPin("000000", wrapped), /Wrong PIN/);
	await assert.rejects(wrapWithPin("123", {}), /at least 4/);
});

test("buildZip emits valid STORE ZIP archive with CRC-32 and duplicate name disambiguation", () => {
	const enc = new TextEncoder();
	const zip = buildZip([
		{ name: "hello.txt", bytes: enc.encode("hello world"), mtime: Date.UTC(2026, 11, 17, 12, 0, 0) },
		{ name: "hello.txt", bytes: enc.encode("second copy"), mtime: Date.UTC(2026, 11, 17, 12, 0, 0) },
	]);
	const view = new DataView(zip.buffer, zip.byteOffset, zip.byteLength);
	// Local file header signature PK\x03\x04
	assert.equal(view.getUint32(0, true), 0x04034b50);
	// EOCD signature PK\x05\x06 at end
	assert.equal(view.getUint32(zip.length - 22, true), 0x06054b50);
	// Entry count = 2
	assert.equal(view.getUint16(zip.length - 12, true), 2);
	// Standard IEEE CRC-32 for "hello world" is 0x0d4a1185
	assert.equal(crc32(enc.encode("hello world")), 0x0d4a1185);
	assert.ok(new TextDecoder().decode(zip).includes("hello (2).txt"));
});
