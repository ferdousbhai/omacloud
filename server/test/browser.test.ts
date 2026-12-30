import assert from "node:assert/strict";
import { test } from "node:test";

// @ts-ignore: the browser page's own script, plain JavaScript
import { ByteBudget, ByteLimitError, MAX_LISTING_ENTRIES, MAX_LISTING_PAGES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_TOTAL_BYTES, readResponseBytes } from "../../web/bounded.js";
// @ts-ignore: plain JavaScript Dropbox client
import { Dropbox } from "../../web/dropbox.js";
// @ts-ignore: the browser page's own script, plain JavaScript
import { allSnapshots, coalesceRanges, fileVersions, newestSnapshot, placeFiles, prunePending, recentlyDeleted } from "../../web/vault.js";
// @ts-ignore: plain JavaScript S3 client
import { Bucket } from "../../web/s3.js";
// @ts-ignore: plain JavaScript Google Drive client
import { Gdrive } from "../../web/gdrive.js";
// @ts-ignore: plain JavaScript WASM reader core + Worker bridge
import { createReader, instantiateReader } from "../../web/reader-core.js";
// @ts-ignore: plain JavaScript Worker bridge
import { createWorkerBridge } from "../../web/reader.js";
// @ts-ignore: plain JavaScript session module
import { deserializeSession, serializeSession, unwrapWithPin, wrapWithPin } from "../../web/session.js";
// @ts-ignore: plain JavaScript virtualizer math
import { gridLayout, scrollTopForIndex, virtualWindow } from "../../web/virtual.js";
// @ts-ignore: plain JavaScript ZIP builder
import { buildZip, crc32 } from "../../web/zip.js";
import { existsSync, readFileSync } from "node:fs";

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

test("Bucket.latestHeadSnapshot jumps past thousands of heads via synced/ + start-after", async () => {
	const origFetch = globalThis.fetch;
	const seenUrls: string[] = [];
	const xml = (keys: string[]) =>
		`<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key><LastModified>2026-12-19T00:00:00Z</LastModified></Contents>`).join("")}</ListBucketResult>`;
	globalThis.fetch = (async (input: string | URL | Request) => {
		const u = new URL(String(input));
		seenUrls.push(u.href);
		if (u.searchParams.get("list-type") === "2") {
			const prefix = u.searchParams.get("prefix") ?? "";
			if (prefix === "omacloud-coordination/synced/") {
				return new Response(xml(["omacloud-coordination/synced/alarm.json", "omacloud-coordination/synced/thinkpad.json"]), { status: 200 });
			}
			if (prefix === "omacloud-coordination/heads/") {
				assert.equal(u.searchParams.get("start-after"), "omacloud-coordination/heads/00000000000000023970.json");
				return new Response(xml(["omacloud-coordination/heads/00000000000000023971.json"]), { status: 200 });
			}
		}
		if (u.pathname.endsWith("/synced/alarm.json")) return new Response("23970", { status: 200 });
		if (u.pathname.endsWith("/synced/thinkpad.json")) return new Response("23965", { status: 200 });
		if (u.pathname.endsWith("/heads/00000000000000023971.json")) {
			return new Response(JSON.stringify({ seq: 23971, snapshot: "snap-23971" }), { status: 200 });
		}
		return new Response("NotFound", { status: 404 });
	}) as typeof fetch;
	try {
		const b = new Bucket({
			endpoint: "https://example.r2.cloudflarestorage.com",
			bucket: "my-bucket",
			root: "",
			region: "auto",
			accessKeyId: "AKIA",
			secretAccessKey: "secret",
		});
		assert.equal(await b.latestHeadSnapshot(), "snap-23971");
		assert.equal(seenUrls.length, 6, "changed probe + synced/ + start-after takes 6 subrequests");
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("Bucket.latestHeadSnapshot uses changed h=<seq> hint with zero ListObjectsV2 calls", async () => {
	const origFetch = globalThis.fetch;
	const seenUrls: string[] = [];
	globalThis.fetch = (async (input: string | URL | Request) => {
		const u = new URL(String(input));
		seenUrls.push(u.href);
		assert.notEqual(u.searchParams.get("list-type"), "2", "hinted changed should skip ListObjectsV2");
		if (u.pathname.endsWith("/omacloud-coordination/changed")) {
			return new Response("0123456789abcdef h=23972", { status: 200 });
		}
		if (u.pathname.endsWith("/heads/00000000000000023972.json")) {
			return new Response(JSON.stringify({ seq: 23972, snapshot: "snap-23972" }), { status: 200 });
		}
		return new Response("NotFound", { status: 404 });
	}) as typeof fetch;
	try {
		const b = new Bucket({
			endpoint: "https://example.r2.cloudflarestorage.com",
			bucket: "my-bucket",
			root: "",
			region: "auto",
			accessKeyId: "AKIA",
			secretAccessKey: "secret",
		});
		assert.equal(await b.latestHeadSnapshot(), "snap-23972");
		assert.equal(seenUrls.length, 3, "changed + hinted head + next-head check = 3 Class B GETs");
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

test("createWorkerBridge handles async RPC, transferable buffers, batch blobs, and error propagation", async () => {
	// Fake Worker backed by reader-core with mock WASM ABI exports (and real WASM if built).
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const heap = new WebAssembly.Memory({ initial: 1 });
	let cursor = 64;
	const writeResult = (failed: number, payload: Uint8Array) => {
		const ptr = cursor;
		cursor += 5 + payload.length;
		const view = new DataView(heap.buffer);
		view.setUint32(ptr, payload.length, true);
		const mem = new Uint8Array(heap.buffer);
		mem[ptr + 4] = failed;
		mem.set(payload, ptr + 5);
		return ptr;
	};
	const readSlice = (ptr: number, len: number) => new Uint8Array(heap.buffer).slice(ptr, ptr + len);
	const mockWasm = {
		memory: heap,
		alloc: (len: number) => {
			const ptr = cursor;
			cursor += Math.max(1, len);
			return ptr;
		},
		dealloc: () => {},
		blob: (idPtr: number, idLen: number, dataPtr: number, dataLen: number) => {
			const id = dec.decode(readSlice(idPtr, idLen));
			if (id === "bad") return writeResult(1, enc.encode("corrupt blob"));
			const bytes = readSlice(dataPtr, dataLen);
			// Invert bytes to simulate decryption
			for (let i = 0; i < bytes.length; i++) bytes[i] ^= 0xff;
			return writeResult(0, bytes);
		},
	};

	const transfersSeen: unknown[][] = [];
	const core = createReader(mockWasm);
	const mockWorker = {
		onmessage: null as ((ev: { data: unknown }) => void) | null,
		onerror: null as ((ev: { message?: string }) => void) | null,
		postMessage(msg: { id: number; op: string; args?: unknown[] }, transfer: unknown[] = []) {
			transfersSeen.push(transfer);
			queueMicrotask(() => {
				try {
					if (msg.op === "init") {
						this.onmessage?.({ data: { id: msg.id, ok: true } });
						return;
					}
					const value = (core as Record<string, (...a: unknown[]) => unknown>)[msg.op](...(msg.args ?? []));
					this.onmessage?.({ data: { id: msg.id, ok: true, value } });
				} catch (err) {
					this.onmessage?.({ data: { id: msg.id, ok: false, error: (err as Error).message } });
				}
			});
		},
		terminate() {},
	};

	const bridge = createWorkerBridge(mockWorker);
	const dummyWasm = new Uint8Array([0, 97, 115, 109]).buffer;
	await bridge.init(dummyWasm);
	assert.equal(transfersSeen[0].length, 1);

	const pack = new Uint8Array([0x00, 0x0f, 0xf0, 0xaa, 0x55]);
	const results = await bridge.call(
		"blobs",
		[
			[
				{ id: "b1", offset: 0, length: 2 },
				{ id: "b2", offset: 3, length: 2 },
			],
			pack,
		],
		[pack.buffer],
	);
	assert.deepEqual(results, [new Uint8Array([0xff, 0xf0]), new Uint8Array([0x55, 0xaa])]);
	await assert.rejects(bridge.call("blob", ["bad", new Uint8Array([1])]), /corrupt blob/);

	// If the built WASM artifact is present locally, also verify real WASM crypto via instantiateReader.
	const wasmCandidates = [
		new URL("../public/omacloud_web.wasm", import.meta.url).pathname,
		new URL("../../target/wasm32-unknown-unknown/release/omacloud_web.wasm", import.meta.url).pathname,
	];
	const realWasmPath = wasmCandidates.find((p) => existsSync(p));
	if (realWasmPath) {
		const realCore = await instantiateReader(readFileSync(realWasmPath));
		// Invalid recovery code returns a structured error from Rust WASM rather than trapping.
		assert.throws(() => realCore.recoveryRoot("not-a-valid-code"));
		// Combined scrypt RAM/work bombs are rejected cleanly without OOM-trapping WASM.
		const enc = new TextEncoder();
		assert.throws(() => realCore.open("pw", enc.encode(JSON.stringify({ N: 2097152, r: 8, p: 1, salt: "AAAA", data: "AAAA" }))));
		assert.throws(() => realCore.open("pw", enc.encode(JSON.stringify({ N: 262144, r: 16, p: 16, salt: "AAAA", data: "AAAA" }))));
		// openKey + keyFingerprint returns a deterministic 64-hex master key fingerprint.
		const master = JSON.stringify({
			encrypt: btoa(String.fromCharCode(...new Uint8Array(32).fill(1))),
			mac: {
				k: btoa(String.fromCharCode(...new Uint8Array(16).fill(2))),
				r: btoa(String.fromCharCode(...new Uint8Array(16).fill(3))),
			},
		});
		realCore.openKey(master);
		const fp = realCore.keyFingerprint();
		assert.match(fp, /^[0-9a-f]{64}$/);
	}
});

test("virtualWindow and gridLayout keep DOM tiny and preserve exact scroll height across modes", () => {
	for (const mode of ["list", "grid", "photos"] as const) {
		const layout = gridLayout({ containerWidth: 1200, mode, rootFontPx: 16 });
		assert.ok(layout.cols >= 1);
		assert.ok(layout.rowHeight > 0);
		if (mode === "list") assert.equal(layout.cols, 1);
		else assert.ok(layout.cols >= 5);

		const total = 10_000;
		const totalRows = Math.ceil(total / layout.cols);
		const stride = layout.rowHeight + layout.gap;
		const unvirtualizedHeight = totalRows * stride - layout.gap;

		for (const scrollTop of [0, Math.floor(unvirtualizedHeight / 2), Math.max(0, unvirtualizedHeight - 700)]) {
			const win = virtualWindow({
				total,
				scrollTop,
				viewportHeight: 700,
				cols: layout.cols,
				rowHeight: layout.rowHeight,
				gap: layout.gap,
				padTop: layout.padTop,
				overscan: 3,
			});
			const renderedCount = win.endIndex - win.startIndex;
			assert.ok(renderedCount > 0 && renderedCount < 250, `mode=${mode} rendered=${renderedCount}`);
			const renderedRows = win.endRow - win.startRow;
			const renderedHeight = renderedRows * stride - layout.gap;
			const totalVirtualHeight =
				(win.topSpacer > 0 ? win.topSpacer + layout.gap : 0) +
				renderedHeight +
				(win.bottomSpacer > 0 ? win.bottomSpacer + layout.gap : 0);
			assert.ok(
				Math.abs(totalVirtualHeight - unvirtualizedHeight) < 1e-6,
				`mode=${mode} scroll=${scrollTop} virtual=${totalVirtualHeight} expected=${unvirtualizedHeight}`,
			);
		}
	}

	assert.equal(virtualWindow({ total: 0 }).endIndex, 0);
	const jumped = scrollTopForIndex({ index: 500, cols: 5, rowHeight: 120, gap: 4, padTop: 16, scrollTop: 0, viewportHeight: 600 });
	assert.ok(jumped > 10_000);
});

test("coalesceRanges merges nearby same-pack blobs and respects gaps, spans, and packs", () => {
	const runs = coalesceRanges(
		[
			{ i: 0, id: "a", pack: "p1", offset: 100, length: 500 },
			{ i: 1, id: "b", pack: "p1", offset: 600, length: 400 }, // exact adjacent
			{ i: 2, id: "c", pack: "p1", offset: 1500, length: 200 }, // 500B gap <= 64KiB
			{ i: 3, id: "d", pack: "p1", offset: 200_000, length: 100 }, // huge gap -> new run
			{ i: 4, id: "e", pack: "p2", offset: 0, length: 300 }, // different pack
			{ i: 5, id: "a", pack: "p1", offset: 100, length: 500 }, // duplicate chunk
		],
		{ maxGap: 64 * 1024, maxSpan: 8 * 1024 * 1024 },
	);
	assert.equal(runs.length, 3);
	const p1First = runs.find((r: { pack: string; offset: number }) => r.pack === "p1" && r.offset === 100);
	assert.ok(p1First);
	assert.equal(p1First.length, 1600);
	assert.equal(p1First.items.length, 4);
	assert.deepEqual(
		p1First.items.map((it: { i: number; offset: number }) => [it.i, it.offset]),
		[
			[0, 0],
			[5, 0],
			[1, 500],
			[2, 1400],
		],
	);
});

test("Gdrive.resolveFile deduplicates concurrent in-flight files.list queries for the same pack", async () => {
	const origFetch = globalThis.fetch;
	let listCalls = 0;
	globalThis.fetch = (async (url: string | URL | Request) => {
		const s = String(url);
		if (s.includes("/token")) {
			return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
		}
		listCalls++;
		await new Promise((r) => setTimeout(r, 10));
		const q = new URL(s).searchParams.get("q") ?? "";
		if (q.includes("name = 'Omacloud'")) return new Response(JSON.stringify({ files: [{ id: "f-root" }] }), { status: 200 });
		if (q.includes("name = 'data'")) return new Response(JSON.stringify({ files: [{ id: "f-data" }] }), { status: 200 });
		if (q.includes("name = 'ab'")) return new Response(JSON.stringify({ files: [{ id: "f-ab" }] }), { status: 200 });
		if (q.includes("name = 'ab1234'")) return new Response(JSON.stringify({ files: [{ id: "file-pack" }] }), { status: 200 });
		return new Response(JSON.stringify({ files: [] }), { status: 200 });
	}) as typeof fetch;
	try {
		const g = new Gdrive({
			clientId: "cid",
			clientSecret: "csec",
			refreshToken: "rt",
			root: "/Omacloud",
			apiUrl: "https://drive.test",
			tokenUrl: "https://drive.test/token",
		});
		const ids = await Promise.all([
			g.resolveFile("data/ab/ab1234"),
			g.resolveFile("data/ab/ab1234"),
			g.resolveFile("data/ab/ab1234"),
			g.resolveFile("data/ab/ab1234"),
		]);
		assert.deepEqual(ids, ["file-pack", "file-pack", "file-pack", "file-pack"]);
		// Exactly 4 queries total: Omacloud, data, ab, ab1234 — NOT 16!
		assert.equal(listCalls, 4);
	} finally {
		globalThis.fetch = origFetch;
	}
});

// Helper: assert ByteLimitError with expected scope ("response" | "aggregate").
const isLimit = (scope: "response" | "aggregate") => (err: unknown) =>
	err instanceof ByteLimitError && (err as { scope?: string }).scope === scope;

// Helper: build a ReadableStream that counts every pull() and records cancel().
function trackedStream(chunks: Uint8Array[], delayMs = 0) {
	let pulls = 0;
	let bytesPulled = 0;
	let cancelled = false;
	let idx = 0;
	const stream = new ReadableStream<Uint8Array>(
		{
			async pull(controller) {
				if (delayMs > 0) await new Promise((r) => setTimeout(r, delayMs));
				if (cancelled) return;
				if (idx >= chunks.length) {
					controller.close();
					return;
				}
				const chunk = chunks[idx++];
				pulls++;
				bytesPulled += chunk.byteLength;
				controller.enqueue(chunk);
			},
			cancel() {
				cancelled = true;
			},
		},
		{ highWaterMark: 0 },
	);
	return {
		stream,
		get pulls() {
			return pulls;
		},
		get bytesPulled() {
			return bytesPulled;
		},
		get cancelled() {
			return cancelled;
		},
	};
}

test("readResponseBytes rejects oversized or invalid Content-Length before pulling any body chunks", async () => {
	const oversized = trackedStream([new Uint8Array(256), new Uint8Array(256)]);
	const res = new Response(oversized.stream, {
		status: 200,
		headers: { "content-length": "1048576" },
	});
	await assert.rejects(readResponseBytes(res, { maxBytes: 1024, label: "Snapshot" }), isLimit("response"));
	assert.equal(oversized.pulls, 0, "oversized Content-Length must never pull body chunks");
	assert.equal(oversized.cancelled, true, "oversized response body must be cancelled");

	for (const badHeader of ["100, 200", "-5", "not-a-number"]) {
		const bad = trackedStream([new Uint8Array(64)]);
		await assert.rejects(
			readResponseBytes(new Response(bad.stream, { headers: { "content-length": badHeader } }), { maxBytes: 1024 }),
			/invalid Content-Length/i,
		);
		assert.equal(bad.pulls, 0);
		assert.equal(bad.cancelled, true);
	}
});

test("readResponseBytes aborts chunked and lying Content-Length streams mid-stream and reconciles budgets", async () => {
	// Chunked (no Content-Length): 10 x 256B = 2560B against 600B cap -> aborts on chunk 3.
	const chunked = trackedStream(Array.from({ length: 10 }, () => new Uint8Array(256)));
	await assert.rejects(readResponseBytes(new Response(chunked.stream, { status: 200 }), { maxBytes: 600, label: "Snapshot" }), isLimit("response"));
	assert.equal(chunked.pulls, 3, "must abort as soon as cumulative bytes exceed limit");
	assert.equal(chunked.cancelled, true);

	// Lying Content-Length claims 16 bytes while stream emits 10 x 256B.
	const lying = trackedStream(Array.from({ length: 10 }, () => new Uint8Array(256)));
	await assert.rejects(
		readResponseBytes(new Response(lying.stream, { status: 200, headers: { "content-length": "16" } }), { maxBytes: 600 }),
		isLimit("response"),
	);
	assert.equal(lying.pulls, 3);
	assert.equal(lying.cancelled, true);

	// Over-declared Content-Length (800B) with shorter actual stream (100B) reconciles unused reservation.
	const budget = new ByteBudget(900);
	const first = await readResponseBytes(
		new Response(new Uint8Array(100), { status: 200, headers: { "content-length": "800" } }),
		{ maxBytes: 1000, budget },
	);
	assert.equal(first.byteLength, 100);
	assert.equal(budget.used, 100);
	const second = await readResponseBytes(new Response(new Uint8Array(700), { status: 200 }), { maxBytes: 1000, budget });
	assert.equal(second.byteLength, 700);
	assert.equal(budget.used, 800);
});

test("Bucket, Gdrive, and Dropbox enforce per-response, range, and streaming limits before buffering", async () => {
	const origFetch = globalThis.fetch;
	const enc = new TextEncoder();

	// 1. S3 / Hosted R2 (Bucket)
	try {
		const b = new Bucket({
			endpoint: "https://example.r2.cloudflarestorage.com",
			bucket: "b",
			root: "",
			region: "auto",
			accessKeyId: "AKIA",
			secretAccessKey: "secret",
		});

		const overCl = trackedStream([new Uint8Array(200)]);
		const overChunked = trackedStream(Array.from({ length: 8 }, () => new Uint8Array(200)));
		const overRange = trackedStream(Array.from({ length: 8 }, () => new Uint8Array(100)));
		const overHead = trackedStream([new Uint8Array(1024)]);

		globalThis.fetch = (async (input: string | URL | Request) => {
			const u = new URL(String(input));
			if (u.pathname.endsWith("/snapshots/ok")) {
				return new Response(enc.encode('{"time":"2026-12-20T00:00:00Z","tree":"t1"}'), {
					status: 200,
					headers: { "content-length": "42" },
				});
			}
			if (u.pathname.endsWith("/snapshots/over-cl")) {
				return new Response(overCl.stream, { status: 200, headers: { "content-length": "999999" } });
			}
			if (u.pathname.endsWith("/snapshots/over-chunked")) {
				return new Response(overChunked.stream, { status: 200 });
			}
			if (u.pathname.endsWith("/data/aa/aapack")) {
				// Malicious server ignores Range and streams 800B for a 150B request.
				return new Response(overRange.stream, { status: 200 });
			}
			if (u.pathname.endsWith("/omacloud-coordination/changed")) {
				return new Response("abc h=5", { status: 200 });
			}
			if (u.pathname.endsWith("/heads/00000000000000000005.json")) {
				return new Response(overHead.stream, { status: 200, headers: { "content-length": "10485760" } });
			}
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const okBytes = await b.read("snapshots/ok", undefined, undefined, { maxBytes: 1024 });
		assert.equal(new TextDecoder().decode(okBytes), '{"time":"2026-12-20T00:00:00Z","tree":"t1"}');

		await assert.rejects(b.read("snapshots/over-cl", undefined, undefined, { maxBytes: 1024 }), isLimit("response"));
		assert.equal(overCl.pulls, 0);
		assert.equal(overCl.cancelled, true);

		await assert.rejects(b.read("snapshots/over-chunked", undefined, undefined, { maxBytes: 500 }), isLimit("response"));
		assert.equal(overChunked.pulls, 3);
		assert.equal(overChunked.cancelled, true);

		await assert.rejects(b.read("data/aa/aapack", 0, 150), isLimit("response"));
		assert.equal(overRange.pulls, 2);
		assert.equal(overRange.cancelled, true);

		// Oversized head file is aborted before buffering and safely returns null.
		assert.equal(await b.latestHeadSnapshot(), null);
		assert.equal(overHead.pulls, 0);
		assert.equal(overHead.cancelled, true);
	} finally {
		globalThis.fetch = origFetch;
	}

	// 2. Google Drive (Gdrive)
	try {
		const overCl = trackedStream([new Uint8Array(200)]);
		const overChunked = trackedStream(Array.from({ length: 8 }, () => new Uint8Array(200)));
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			if (s.includes("/files/f-ok?alt=media")) return new Response(enc.encode('{"time":"2026-12-20T00:00:00Z","tree":"tg"}'), { status: 200 });
			if (s.includes("/files/f-cl?alt=media")) return new Response(overCl.stream, { status: 200, headers: { "content-length": "999999" } });
			if (s.includes("/files/f-ch?alt=media")) return new Response(overChunked.stream, { status: 200 });
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const g = new Gdrive({
			clientId: "cid",
			clientSecret: "csec",
			refreshToken: "rt",
			root: "/Omacloud",
			apiUrl: "https://drive.test",
			tokenUrl: "https://drive.test/token",
		});
		g.files.set("snapshots/ok", "f-ok");
		g.files.set("snapshots/over-cl", "f-cl");
		g.files.set("snapshots/over-ch", "f-ch");

		assert.equal(new TextDecoder().decode(await g.read("snapshots/ok", undefined, undefined, { maxBytes: 1024 })), '{"time":"2026-12-20T00:00:00Z","tree":"tg"}');
		await assert.rejects(g.read("snapshots/over-cl", undefined, undefined, { maxBytes: 1024 }), ByteLimitError);
		assert.equal(overCl.pulls, 0);
		assert.equal(overCl.cancelled, true);
		await assert.rejects(g.read("snapshots/over-ch", undefined, undefined, { maxBytes: 500 }), ByteLimitError);
		assert.equal(overChunked.pulls, 3);
		assert.equal(overChunked.cancelled, true);
	} finally {
		globalThis.fetch = origFetch;
	}

	// 3. Dropbox
	try {
		const overCl = trackedStream([new Uint8Array(200)]);
		const overChunked = trackedStream(Array.from({ length: 8 }, () => new Uint8Array(200)));
		globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
			const s = String(input);
			if (s.includes("/oauth2/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			const arg = JSON.parse(((init?.headers as Record<string, string>)?.["Dropbox-API-Arg"] ?? "{}"));
			if (arg.path === "/Omacloud/snapshots/ok") return new Response(enc.encode('{"time":"2026-12-20T00:00:00Z","tree":"td"}'), { status: 200 });
			if (arg.path === "/Omacloud/snapshots/over-cl") return new Response(overCl.stream, { status: 200, headers: { "content-length": "999999" } });
			if (arg.path === "/Omacloud/snapshots/over-ch") return new Response(overChunked.stream, { status: 200 });
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const d = new Dropbox({ appKey: "app", refreshToken: "rt", root: "/Omacloud" });
		assert.equal(new TextDecoder().decode(await d.read("snapshots/ok", undefined, undefined, { maxBytes: 1024 })), '{"time":"2026-12-20T00:00:00Z","tree":"td"}');
		await assert.rejects(d.read("snapshots/over-cl", undefined, undefined, { maxBytes: 1024 }), ByteLimitError);
		assert.equal(overCl.pulls, 0);
		assert.equal(overCl.cancelled, true);
		await assert.rejects(d.read("snapshots/over-ch", undefined, undefined, { maxBytes: 500 }), ByteLimitError);
		assert.equal(overChunked.pulls, 3);
		assert.equal(overChunked.cancelled, true);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("newestSnapshot fallback and allSnapshots enforce per-snapshot and aggregate limits across concurrent fetches", async () => {
	const origFetch = globalThis.fetch;
	const dec = new TextDecoder();
	const xml = (keys: string[]) =>
		`<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key><LastModified>2026-12-20T00:00:00Z</LastModified></Contents>`).join("")}</ListBucketResult>`;
	const makeBucket = () =>
		new Bucket({
			endpoint: "https://example.r2.cloudflarestorage.com",
			bucket: "my-bucket",
			root: "",
			region: "auto",
			accessKeyId: "AKIA",
			secretAccessKey: "secret",
		});

	try {
		// A. Default MAX_SNAPSHOT_BYTES (512 KiB) rejects oversized head snapshot immediately without falling back.
		let listCalls = 0;
		const hugeHeadSnap = trackedStream([new Uint8Array(512)]);
		globalThis.fetch = (async (input: string | URL | Request) => {
			const u = new URL(String(input));
			if (u.searchParams.get("list-type") === "2") {
				listCalls++;
				return new Response(xml([]), { status: 200 });
			}
			if (u.pathname.endsWith("/omacloud-coordination/changed")) return new Response("abc h=1", { status: 200 });
			if (u.pathname.endsWith("/heads/00000000000000000001.json")) return new Response(JSON.stringify({ seq: 1, snapshot: "big-head" }), { status: 200 });
			if (u.pathname.endsWith("/snapshots/big-head")) {
				return new Response(hugeHeadSnap.stream, { status: 200, headers: { "content-length": String(MAX_SNAPSHOT_BYTES + 1) } });
			}
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const cacheA = new Map();
		await assert.rejects(
			newestSnapshot(makeBucket(), (b: Uint8Array) => JSON.parse(dec.decode(b)), cacheA, Promise.resolve()),
			isLimit("response"),
		);
		assert.equal(listCalls, 0, "oversized head snapshot must fail fast without falling back");
		assert.equal(hugeHeadSnap.pulls, 0);
		assert.equal(hugeHeadSnap.cancelled, true);
		assert.equal(cacheA.size, 0);

		// B. Aggregate limit with Content-Length across fallback snapshots: 6 x 300B > 1000B budget.
		const clStreams = new Map<string, ReturnType<typeof trackedStream>>();
		globalThis.fetch = (async (input: string | URL | Request) => {
			const u = new URL(String(input));
			if (u.searchParams.get("list-type") === "2") {
				if (u.searchParams.get("prefix") === "snapshots/") {
					return new Response(xml(["snapshots/s1", "snapshots/s2", "snapshots/s3", "snapshots/s4", "snapshots/s5", "snapshots/s6"]), { status: 200 });
				}
				return new Response(xml([]), { status: 200 });
			}
			const m = u.pathname.match(/\/snapshots\/(s\d)$/);
			if (m) {
				const pad = "x".repeat(250);
				const payload = new TextEncoder().encode(JSON.stringify({ time: `2026-12-20T00:00:0${m[1][1]}Z`, tree: "t", pad })).slice(0, 300);
				const st = trackedStream([payload], 5);
				clStreams.set(m[1], st);
				return new Response(st.stream, { status: 200, headers: { "content-length": String(payload.byteLength) } });
			}
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const cacheB = new Map();
		await assert.rejects(
			newestSnapshot(makeBucket(), (b: Uint8Array) => JSON.parse(dec.decode(b)), cacheB, Promise.resolve(), {
				maxSnapshotBytes: 500,
				maxTotalBytes: 1000,
				concurrency: 4,
			}),
			isLimit("aggregate"),
		);
		assert.equal(cacheB.size, 0);
		const totalPulledB = [...clStreams.values()].reduce((s, st) => s + st.bytesPulled, 0);
		assert.ok(totalPulledB <= 1000, `expected <= 1000 bytes pulled, got ${totalPulledB}`);
		assert.ok([...clStreams.values()].some((st) => st.pulls === 0 && st.cancelled), "snapshot exceeding remaining aggregate budget must be rejected before pulling");

		// C. Aggregate limit across concurrent chunked streams (no Content-Length) in both newestSnapshot & allSnapshots.
		for (const mode of ["newest", "all"] as const) {
			const chunkStreams: Array<ReturnType<typeof trackedStream>> = [];
			globalThis.fetch = (async (input: string | URL | Request) => {
				const u = new URL(String(input));
				if (u.searchParams.get("list-type") === "2") {
					if (u.searchParams.get("prefix") === "snapshots/") {
						return new Response(xml(["snapshots/c1", "snapshots/c2", "snapshots/c3", "snapshots/c4", "snapshots/c5", "snapshots/c6"]), { status: 200 });
					}
					return new Response(xml([]), { status: 200 });
				}
				if (/\/snapshots\/c\d$/.test(u.pathname)) {
					// 5 chunks of 100B = 500B per snapshot (3000B total), no Content-Length.
					const st = trackedStream(Array.from({ length: 5 }, () => new Uint8Array(100)), 2);
					chunkStreams.push(st);
					return new Response(st.stream, { status: 200 });
				}
				return new Response("NotFound", { status: 404 });
			}) as typeof fetch;

			const cacheC = new Map();
			const run =
				mode === "newest"
					? newestSnapshot(makeBucket(), (b: Uint8Array) => JSON.parse(dec.decode(b)), cacheC, Promise.resolve(), {
							maxSnapshotBytes: 600,
							maxTotalBytes: 950,
							concurrency: 4,
						})
					: allSnapshots(makeBucket(), (b: Uint8Array) => JSON.parse(dec.decode(b)), cacheC, {
							maxSnapshotBytes: 600,
							maxTotalBytes: 950,
							concurrency: 4,
						});
			await assert.rejects(run, isLimit("aggregate"));
			assert.equal(cacheC.size, 0);
			assert.ok(chunkStreams.length <= 4, `should abort before starting remaining snapshots (${chunkStreams.length})`);
			const totalChunksPulled = chunkStreams.reduce((s, st) => s + st.pulls, 0);
			// Total buffered bytes never exceeds 950; at most a single rejected chunk per concurrent worker is pulled before cancel.
			assert.ok(totalChunksPulled < 20, `expected mid-stream abort well below 30 total chunks, got ${totalChunksPulled}`);
			assert.ok(chunkStreams.some((st) => st.cancelled), "in-flight chunked streams must be cancelled");
		}
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("newestSnapshot fallback decodes incrementally without retaining all raw buffers and skips reads if unlock fails", async () => {
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const names = Array.from({ length: 12 }, (_, i) => `snap-${String(i).padStart(2, "0")}`);

	let readsStarted = 0;
	let pendingRaw = 0;
	let maxPendingRaw = 0;
	let decodedBeforeAllStarted = 0;

	const storage = {
		list: async () => names,
		read: async (path: string) => {
			readsStarted++;
			const id = path.slice("snapshots/".length);
			const num = Number(id.slice(5));
			await new Promise((r) => setTimeout(r, 3));
			pendingRaw++;
			if (pendingRaw > maxPendingRaw) maxPendingRaw = pendingRaw;
			return enc.encode(JSON.stringify({ time: `2026-12-20T00:00:${String(num).padStart(2, "0")}Z`, tree: `t-${id}` }));
		},
	};
	const decode = async (stored: Uint8Array) => {
		if (readsStarted < names.length) decodedBeforeAllStarted++;
		pendingRaw--;
		return JSON.parse(dec.decode(stored));
	};

	const cache = new Map();
	const latest = await newestSnapshot(storage, decode, cache, Promise.resolve(), { concurrency: 2 });
	assert.equal(latest?.name, "snap-11");
	assert.equal(cache.size, 12);
	assert.ok(decodedBeforeAllStarted >= 8, `expected incremental decoding while fetching, got ${decodedBeforeAllStarted}`);
	assert.ok(maxPendingRaw <= 2, `peak raw buffers awaiting decode (${maxPendingRaw}) must not exceed concurrency 2`);
	assert.equal(pendingRaw, 0);

	// Rejected key unlock aborts before any fallback snapshot response is fetched.
	let fetchedOnBadUnlock = 0;
	await assert.rejects(
		newestSnapshot(
			{
				list: async () => names,
				read: async () => {
					fetchedOnBadUnlock++;
					return new Uint8Array(10);
				},
			},
			decode,
			new Map(),
			Promise.reject(new Error("bad password")),
		),
		/bad password/,
	);
	assert.equal(fetchedOnBadUnlock, 0);
});

test("normal snapshots load, decode, and cache cleanly across S3, Google Drive, and Dropbox", async () => {
	const origFetch = globalThis.fetch;
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const decode = (b: Uint8Array) => JSON.parse(dec.decode(b));
	const s1 = JSON.stringify({ time: "2026-12-19T10:00:00Z", tree: "t1", hostname: "a" });
	const s2 = JSON.stringify({ time: "2026-12-20T10:00:00Z", tree: "t2", hostname: "b" });
	assert.ok(MAX_SNAPSHOT_BYTES >= 512 * 1024 && MAX_SNAPSHOT_TOTAL_BYTES >= 4 * 1024 * 1024);

	try {
		// S3 (fallback + allSnapshots + cache reuse)
		let s3Reads = 0;
		const xml = (keys: string[]) =>
			`<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key><LastModified>2026-12-20T00:00:00Z</LastModified></Contents>`).join("")}</ListBucketResult>`;
		globalThis.fetch = (async (input: string | URL | Request) => {
			const u = new URL(String(input));
			if (u.searchParams.get("list-type") === "2") {
				if (u.searchParams.get("prefix") === "snapshots/") return new Response(xml(["snapshots/s1", "snapshots/s2"]), { status: 200 });
				return new Response(xml([]), { status: 200 });
			}
			if (u.pathname.endsWith("/snapshots/s1")) return s3Reads++, new Response(enc.encode(s1), { status: 200, headers: { "content-length": String(s1.length) } });
			if (u.pathname.endsWith("/snapshots/s2")) return s3Reads++, new Response(enc.encode(s2), { status: 200, headers: { "content-length": String(s2.length) } });
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const s3 = new Bucket({ endpoint: "https://acct.r2.cloudflarestorage.com", bucket: "b", root: "", region: "auto", accessKeyId: "k", secretAccessKey: "s" });
		const s3Cache = new Map();
		const s3Latest = await newestSnapshot(s3, decode, s3Cache, Promise.resolve());
		assert.equal(s3Latest?.name, "s2");
		assert.equal(s3Reads, 2);
		const s3All = await allSnapshots(s3, decode, s3Cache);
		assert.deepEqual(
			s3All.map((s: { name: string }) => s.name),
			["s2", "s1"],
		);
		assert.equal(s3Reads, 2, "allSnapshots should reuse cached snapshots");

		// Google Drive
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			if (s.includes("/files?")) {
				const q = new URL(s).searchParams.get("q") ?? "";
				if (q.includes("name = 'Omacloud'")) return new Response(JSON.stringify({ files: [{ id: "f-root" }] }), { status: 200 });
				if (q.includes("name = 'snapshots'")) return new Response(JSON.stringify({ files: [{ id: "f-snaps" }] }), { status: 200 });
				if (q.includes("'f-snaps' in parents")) {
					return new Response(
						JSON.stringify({
							files: [
								{ id: "id-s1", name: "s1", modifiedTime: "2026-12-19T10:00:00Z" },
								{ id: "id-s2", name: "s2", modifiedTime: "2026-12-20T10:00:00Z" },
							],
						}),
						{ status: 200 },
					);
				}
				return new Response(JSON.stringify({ files: [] }), { status: 200 });
			}
			if (s.includes("/files/id-s1?alt=media")) return new Response(enc.encode(s1), { status: 200 });
			if (s.includes("/files/id-s2?alt=media")) return new Response(enc.encode(s2), { status: 200 });
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const gd = new Gdrive({ clientId: "c", clientSecret: "s", refreshToken: "r", root: "/Omacloud", apiUrl: "https://drive.test", tokenUrl: "https://drive.test/token" });
		const gdCache = new Map();
		assert.equal((await newestSnapshot(gd, decode, gdCache, Promise.resolve()))?.name, "s2");
		assert.equal((await allSnapshots(gd, decode, gdCache)).length, 2);

		// Dropbox
		globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
			const s = String(input);
			if (s.includes("/oauth2/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			if (s.endsWith("/2/files/list_folder")) {
				const body = JSON.parse(String(init?.body ?? "{}"));
				if (body.path === "/Omacloud/snapshots") {
					return new Response(
						JSON.stringify({
							entries: [
								{ ".tag": "file", name: "s1", server_modified: "2026-12-19T10:00:00Z" },
								{ ".tag": "file", name: "s2", server_modified: "2026-12-20T10:00:00Z" },
							],
							has_more: false,
						}),
						{ status: 200 },
					);
				}
				return new Response(JSON.stringify({ error_summary: "path/not_found/" }), { status: 409 });
			}
			if (s.endsWith("/2/files/download")) {
				const arg = JSON.parse((init?.headers as Record<string, string>)["Dropbox-API-Arg"]);
				if (arg.path === "/Omacloud/snapshots/s1") return new Response(enc.encode(s1), { status: 200 });
				if (arg.path === "/Omacloud/snapshots/s2") return new Response(enc.encode(s2), { status: 200 });
			}
			return new Response("NotFound", { status: 404 });
		}) as typeof fetch;

		const dbx = new Dropbox({ appKey: "k", refreshToken: "r", root: "/Omacloud" });
		const dbxCache = new Map();
		assert.equal((await newestSnapshot(dbx, decode, dbxCache, Promise.resolve()))?.name, "s2");
		assert.equal((await allSnapshots(dbx, decode, dbxCache)).length, 2);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("MED-10: Bucket, Gdrive, and Dropbox enforce listing page and aggregate entry ceilings with ByteLimitError", async () => {
	const origFetch = globalThis.fetch;
	try {
		// 1. S3 / Bucket.listed: page ceiling & entry ceiling
		let s3Pages = 0;
		globalThis.fetch = (async () => {
			s3Pages++;
			return new Response(
				`<ListBucketResult><Contents><Key>snapshots/s${s3Pages}</Key><LastModified>2026-12-20T00:00:00Z</LastModified></Contents><NextContinuationToken>tok-${s3Pages}</NextContinuationToken></ListBucketResult>`,
				{ status: 200 },
			);
		}) as typeof fetch;
		const b = new Bucket({ endpoint: "https://acct.r2.cloudflarestorage.com", bucket: "b", root: "", region: "auto", accessKeyId: "k", secretAccessKey: "s" });
		await assert.rejects(b.listed("snapshots"), isLimit("aggregate"));
		assert.equal(s3Pages, MAX_LISTING_PAGES, "S3 must stop before fetching page MAX_LISTING_PAGES + 1");

		// Exactly MAX_LISTING_PAGES pages succeeds cleanly.
		s3Pages = 0;
		globalThis.fetch = (async () => {
			s3Pages++;
			const next = s3Pages < MAX_LISTING_PAGES ? `<NextContinuationToken>tok-${s3Pages}</NextContinuationToken>` : "";
			return new Response(
				`<ListBucketResult><Contents><Key>snapshots/s${s3Pages}</Key><LastModified>2026-12-20T00:00:00Z</LastModified></Contents>${next}</ListBucketResult>`,
				{ status: 200 },
			);
		}) as typeof fetch;
		assert.equal((await b.listed("snapshots")).length, MAX_LISTING_PAGES);

		// Entry ceiling (2,000 entries/page -> trips on page 26 at entry 50,001).
		const s3PageBody = (pageIdx: number) => {
			const items = Array.from({ length: 2000 }, (_, i) => `<Contents><Key>snapshots/p${pageIdx}-${i}</Key><LastModified>2026-12-20T00:00:00Z</LastModified></Contents>`).join("");
			return `<ListBucketResult>${items}<NextContinuationToken>t-${pageIdx}</NextContinuationToken></ListBucketResult>`;
		};
		let s3EntryPages = 0;
		globalThis.fetch = (async () => new Response(s3PageBody(++s3EntryPages), { status: 200 })) as typeof fetch;
		await assert.rejects(b.listed("snapshots"), isLimit("aggregate"));
		assert.equal(s3EntryPages, Math.floor(MAX_LISTING_ENTRIES / 2000) + 1);

		// 2. Google Drive / Gdrive.listQuery: page ceiling, entry ceiling, and bounded latestHeadSnapshot
		let gdPages = 0;
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			gdPages++;
			return new Response(JSON.stringify({ files: [{ id: `f-${gdPages}`, name: `n-${gdPages}` }], nextPageToken: `p-${gdPages}` }), { status: 200 });
		}) as typeof fetch;
		const g = new Gdrive({ clientId: "c", clientSecret: "s", refreshToken: "r", root: "/Omacloud", apiUrl: "https://drive.test", tokenUrl: "https://drive.test/token" });
		await assert.rejects(g.listQuery("trashed = false", "nextPageToken,files(id,name)"), isLimit("aggregate"));
		assert.equal(gdPages, MAX_LISTING_PAGES, "Gdrive must stop before fetching page MAX_LISTING_PAGES + 1");

		// Entry ceiling on Gdrive.listQuery
		let gdEntryPages = 0;
		const gdBatch = Array.from({ length: 2000 }, (_, i) => ({ id: `id-${i}`, name: `f-${i}` }));
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			gdEntryPages++;
			return new Response(JSON.stringify({ files: gdBatch, nextPageToken: `p-${gdEntryPages}` }), { status: 200 });
		}) as typeof fetch;
		await assert.rejects(g.listQuery("trashed = false", "nextPageToken,files(id,name)"), isLimit("aggregate"));
		assert.equal(gdEntryPages, Math.floor(MAX_LISTING_ENTRIES / 2000) + 1);

		// Gdrive.latestHeadSnapshot stops at MAX_LISTING_PAGES on an infinite-pagination heads folder.
		let gdHeadPages = 0;
		g.folders.set("omacloud-coordination/heads", ["f-heads"]);
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			gdHeadPages++;
			return new Response(JSON.stringify({ files: [{ id: `h-${gdHeadPages}`, name: `${gdHeadPages}.json` }], nextPageToken: `p-${gdHeadPages}` }), { status: 200 });
		}) as typeof fetch;
		assert.equal(await g.latestHeadSnapshot(), null);
		assert.equal(gdHeadPages, MAX_LISTING_PAGES, "Gdrive.latestHeadSnapshot must enforce MAX_LISTING_PAGES");

		// 3. Dropbox / listed & latestHeadSnapshot: page ceiling & entry ceiling
		let dbxPages = 0;
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/oauth2/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			dbxPages++;
			return new Response(
				JSON.stringify({
					entries: [{ ".tag": "file", name: `s${dbxPages}`, server_modified: "2026-12-20T00:00:00Z" }],
					has_more: true,
					cursor: `c-${dbxPages}`,
				}),
				{ status: 200 },
			);
		}) as typeof fetch;
		const d = new Dropbox({ appKey: "k", refreshToken: "r", root: "/Omacloud" });
		await assert.rejects(d.listed("snapshots"), isLimit("aggregate"));
		assert.equal(dbxPages, MAX_LISTING_PAGES, "Dropbox.listed must stop before fetching page MAX_LISTING_PAGES + 1");

		// Dropbox.latestHeadSnapshot stops at MAX_LISTING_PAGES and returns null safely instead of looping forever.
		dbxPages = 0;
		assert.equal(await d.latestHeadSnapshot(), null);
		assert.equal(dbxPages, MAX_LISTING_PAGES, "Dropbox.latestHeadSnapshot must enforce MAX_LISTING_PAGES");

		// Entry ceiling on Dropbox.listed (counts all entries, including non-file entries).
		let dbxEntryPages = 0;
		const dbxBatch = Array.from({ length: 2000 }, (_, i) => ({ ".tag": "file", name: `f-${i}`, server_modified: "2026-12-20T00:00:00Z" }));
		globalThis.fetch = (async (input: string | URL | Request) => {
			const s = String(input);
			if (s.includes("/oauth2/token")) return new Response(JSON.stringify({ access_token: "tok", expires_in: 3600 }), { status: 200 });
			dbxEntryPages++;
			return new Response(JSON.stringify({ entries: dbxBatch, has_more: true, cursor: `c-${dbxEntryPages}` }), { status: 200 });
		}) as typeof fetch;
		await assert.rejects(d.listed("snapshots"), isLimit("aggregate"));
		assert.equal(dbxEntryPages, Math.floor(MAX_LISTING_ENTRIES / 2000) + 1);

		// Dropbox.latestHeadSnapshot also stops at MAX_LISTING_ENTRIES and returns null safely.
		dbxEntryPages = 0;
		assert.equal(await d.latestHeadSnapshot(), null);
		assert.equal(dbxEntryPages, Math.floor(MAX_LISTING_ENTRIES / 2000) + 1);
	} finally {
		globalThis.fetch = origFetch;
	}
});

test("LOW-5: prunePending clears pending folders from #mkdir and pending files once visible in snapshot tree", async () => {
	const trees: Record<string, Array<{ name: string; type: string; subtree?: string }>> = {
		root1: [
			{ name: "Notes", type: "dir", subtree: "notes1" },
			{ name: "Huge", type: "dir", subtree: "huge" },
		],
		notes1: [{ name: "existing.md", type: "file" }],
		root2: [
			{ name: "Notes", type: "dir", subtree: "notes2" },
			{ name: "Huge", type: "dir", subtree: "huge" },
		],
		notes2: [
			{ name: "existing.md", type: "file" },
			{ name: "Archive", type: "dir", subtree: "empty" },
			{ name: "Sub", type: "dir", subtree: "sub2" },
			{ name: "draft.md", type: "file" },
			{ name: "conflict", type: "file" },
		],
		empty: [],
		sub2: [{ name: "NestedDir", type: "dir", subtree: "empty" }],
		huge: [{ name: "never-read.bin", type: "file" }],
	};
	const readIds: string[] = [];
	const readTree = async (id: string) => {
		readIds.push(id);
		return trees[id] ?? [];
	};

	const pending = [
		{ type: "dir", name: "Archive", where: "Notes", pending: true },
		{ type: "dir", name: "NestedDir", where: "Notes/Sub", pending: true },
		{ type: "file", name: "draft.md", where: "Notes", pending: true },
		{ type: "dir", name: "StillPending", where: "Notes", pending: true },
		{ type: "dir", name: "conflict", where: "Notes", pending: true }, // same name exists as file, not dir
	];

	// Before sync lands in root1, all items stay pending and unrelated "Huge" subtree is never read.
	const before = await prunePending(pending, "root1", readTree);
	assert.equal(before.length, 5);
	assert.ok(!readIds.includes("huge"), "prunePending must not walk unrelated subtrees");

	// Once empty folder Archive, nested folder NestedDir, and file draft.md land in root2, all 3 are pruned.
	readIds.length = 0;
	const after = await prunePending(before, "root2", readTree);
	assert.deepEqual(
		after.map((p: { name: string }) => p.name),
		["StillPending", "conflict"],
	);
	assert.ok(!readIds.includes("huge"));
});
