// Post-sign-in file browser for Omacloud in a browser, lazy-loaded by app.js.
// Reads files straight from the person's own storage and decrypts them here;
// credentials stay in memory only until the tab closes or is locked.

import { account } from "./paste.js";
import * as reader from "./reader.js";
import { Bucket } from "./s3.js";

const BROWSER_CSS_URL = "browser.css";
const cssReady = new Promise((resolve) => {
	const link = document.createElement("link");
	link.rel = "stylesheet";
	link.href = BROWSER_CSS_URL;
	link.onload = link.onerror = resolve;
	document.head.append(link);
});
const $ = (id) => document.getElementById(id);
const say = (words) => ($("status").textContent = words);

function el(tag, props = {}, ...children) {
	const node = Object.assign(document.createElement(tag), props);
	node.append(...children);
	return node;
}

// our own drawings, so nothing is fetched for them
const FOLDER =
	'<svg viewBox="0 0 64 64" aria-hidden="true"><path class="folder-back" d="M6 14a4 4 0 0 1 4-4h14l6 6h24a4 4 0 0 1 4 4v6H6z"/><path class="folder-front" d="M6 22h52v26a4 4 0 0 1-4 4H10a4 4 0 0 1-4-4z"/></svg>';
const folderTpl = document.createElement("template");
folderTpl.innerHTML = FOLDER;
const sheetTpl = document.createElement("template");
sheetTpl.innerHTML =
	'<svg viewBox="0 0 64 64" aria-hidden="true"><path class="sheet" d="M16 6h22l12 12v36a4 4 0 0 1-4 4H16a4 4 0 0 1-4-4V10a4 4 0 0 1 4-4z"/><path class="sheet" d="M38 6v12h12"/><text class="sheet-kind" x="31" y="45"></text></svg>';
function sheetNode(kind) {
	const frag = sheetTpl.content.cloneNode(true);
	frag.querySelector(".sheet-kind").textContent = kind;
	return frag;
}

const icon = (path) => `<svg viewBox="0 0 24 24" aria-hidden="true" class="line"><path d="${path}"/></svg>`;
const CLOCK = icon("M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zm0 4v5l3.5 2");
const PHOTO = icon("M4 5h16v14H4zM4 16l4.5-4.5 3.5 3.5 3-3 5 5M9 9.5a1 1 0 1 0 0-.01");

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
const ending = (name) => (name.includes(".") ? name.split(".").pop().toLowerCase() : "");
const ts = (t) => (t ? Date.parse(t) || 0 : 0);
function kindOf(name) {
	const end = ending(name);
	for (const [kind, types] of Object.entries(KINDS)) if (Object.hasOwn(types, end)) return { kind, type: types[end] };
	return { kind: "other", type: "application/octet-stream" };
}

// how many of the snapshots written last are looked at for the newest
const NEWEST = 5;

// more than this isn't read just to show it
const LOOK_LIMIT = 200e6;
const THUMB_LIMIT = 8e6;
const TEXT_LIMIT = 1e6;
const UPLOAD_LIMIT = 100e6;

const textDecoder = new TextDecoder();
const dateFmt = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
const nameCollator = new Intl.Collator(undefined, { numeric: true });
const coarsePointer = matchMedia("(pointer: coarse)");

let bucket;
// what lets this session upload, if a web link brought it (see paste.js)
let uploader = null;
// files sent from here that no version has yet: [{ name, where, size, mtime }]
let pending = [];
// the snapshot on show, by name
let latestName = "";
// what's still coming of the account's index files (see readIndexes)
let indexes;
// the folders opened so far, from the top: [{ name, tree }]
let trail = [];
// what's open instead of a folder, if anything: "recents" or "photos"
let place = null;
let nodes = [];
let shownNodes = [];
let selected = null;
let selectedRow = null;
const trees = new Map();
const treeLoads = new Map();
const thumbs = new Map();

const kept = (name, fallback) => {
	try {
		return localStorage.getItem(name) || fallback;
	} catch {
		return fallback;
	}
};
const keep = (name, value) => {
	try {
		localStorage.setItem(name, value);
	} catch {}
};
let view = kept("view", "grid");
let sort = kept("sort", "name");
// a place lists files from everywhere: newest first until asked otherwise
let placeSort = "date";

// a few at once: a bucket answers many small reads faster side by side
async function each(items, work, atOnce = 8) {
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

// What's still coming of the account's index files: a blob's read waits
// on it only until the one that lists it is in.
class Indexes {
	seen = new Set();
	coming = 0;
	failed = null;
	#next = null;
	#wake = null;
	// one more is in, or failed
	arrived(error) {
		this.coming--;
		if (error) this.failed = error;
		this.#wake?.();
		this.#next = this.#wake = null;
	}
	next() {
		return (this.#next ??= new Promise((wake) => (this.#wake = wake)));
	}
}

// Take in the index files not seen yet: fetched at once, while `opened` (the
// key) is still on its way, and each taken in as it arrives. The newest
// comes first, as the newest version's folders are in it, then the oldest,
// which holds most of the rest (the first sync's, or what the daily tidy
// merged), then the others newest first.
async function readIndexes(opened) {
	const these = indexes;
	these.coming++;
	let fresh;
	try {
		fresh = (await bucket.listed("index")).filter((file) => !these.seen.has(file.name));
	} catch (e) {
		return these.arrived(e);
	}
	fresh.sort((a, b) => ts(b.modified) - ts(a.modified));
	if (fresh.length > 2) fresh.splice(1, 0, fresh.pop());
	for (const { name } of fresh) these.seen.add(name);
	these.coming += fresh.length;
	these.arrived();
	await each(fresh, async ({ name }) => {
		try {
			const stored = await bucket.read(`index/${name}`);
			await opened;
			reader.addIndex(stored);
			these.arrived();
		} catch (e) {
			// read again by the next refresh
			these.seen.delete(name);
			these.arrived(e);
		}
	});
}

// Where a blob is, once an index file says.
async function locate(id) {
	for (;;) {
		try {
			return reader.locate(id);
		} catch (e) {
			if (!indexes.coming) throw indexes.failed ?? e;
		}
		await indexes.next();
	}
}

async function readBlob(id) {
	const at = await locate(id);
	return reader.blob(id, await bucket.read(`data/${at.pack.slice(0, 2)}/${at.pack}`, at.offset, at.length));
}

function prepareNode(node) {
	node._lower = node.name.toLowerCase();
	node._ts = ts(node.mtime);
	node._when = node.mtime ? dateFmt.format(new Date(node._ts)) : "";
	if (node.type !== "dir") {
		const end = ending(node.name);
		node._end = end.slice(0, 4).toUpperCase();
		node._kind = kindOf(node.name).kind;
	}
	return node;
}

async function readTree(id) {
	const cached = trees.get(id);
	if (cached) return cached;
	let loading = treeLoads.get(id);
	if (!loading) {
		loading = readBlob(id)
			.then((bytes) => {
				const list = JSON.parse(textDecoder.decode(bytes)).nodes.map(prepareNode);
				trees.set(id, list);
				return list;
			})
			.finally(() => treeLoads.delete(id));
		treeLoads.set(id, loading);
	}
	return loading;
}

// a file's content, in order; `progress` hears how far along it is
async function readFile(node, progress) {
	const ids = node.content || [];
	let done = 0;
	const parts = await each(
		ids,
		async (id) => {
			const bytes = await readBlob(id);
			progress?.(++done / ids.length);
			return bytes;
		},
		4,
	);
	return new Blob(parts, { type: kindOf(node.name).type });
}

async function makeBucket(found) {
	if (found.dropbox) {
		const { Dropbox } = await import("./dropbox.js");
		return new Dropbox(found.dropbox);
	}
	if (found.gdrive) {
		const { Gdrive } = await import("./gdrive.js");
		return new Gdrive(found.gdrive);
	}
	return new Bucket({
		endpoint: found.endpoint,
		bucket: found.bucket,
		root: found.root,
		region: found.region,
		accessKeyId: found.key,
		secretAccessKey: found.secret,
	});
}

// The repository's key: the one a code carries, or the one the password
// opens.
async function unlock(found) {
	if (found.master) {
		await reader.load();
		reader.openKey(found.master);
		return;
	}
	// let "Opening…" show before the password is worked out, which takes a moment
	await new Promise((shown) => setTimeout(shown, 20));
	const [, keys] = await Promise.all([reader.load(), bucket.list("keys")]);
	if (!keys.length) {
		const where = found.dropbox ? "this Dropbox" : found.gdrive ? "this Google Drive" : "";
		throw new Error(where ? `There are no Omacloud files in ${where}.` : "There are no Omacloud files here. Check the bucket and its folder.");
	}
	let opened = false;
	for (const key of keys) {
		try {
			reader.open(found.password, await bucket.read(`keys/${key}`));
			opened = true;
			break;
		} catch {}
	}
	if (!opened) throw new Error("The password does not open these files.");
}

// Open an account: what a pasted code, the form or a web link said (see
// paste.js). Only a link's session may upload.
export async function connectAccount(found, upload = null) {
	const status = (words) => ($("signin-status").textContent = words);
	status("Opening…");
	uploader = upload;
	bucket = await makeBucket(found);
	indexes = new Indexes();
	// what's listed and fetched comes in while the key is opened
	const opened = unlock(found);
	readIndexes(opened);
	const [, latest] = await Promise.all([opened.then(() => status("Finding your files…")), newest(opened)]);
	// a code's key opens only the repository it was made for: after a key
	// rotation, that one is gone
	if (!latest) throw new Error(found.master ? "There are no files here. Make a new code on one of your computers." : "No files are synced yet.");
	trail = [{ name: "Files", tree: latest.tree }];
	$("connect").reset();
	$("pasted").value = "";
	status("");
	$("signin").hidden = true;
	await Promise.all([sidebar(), cssReady]);
	home();
}

// The newest snapshot; the files are fetched before `opened` (the key) is.
async function newest(opened) {
	const written = (await bucket.listed("snapshots")).sort((a, b) => ts(b.modified) - ts(a.modified));
	const cut = written[Math.min(NEWEST, written.length) - 1]?.modified;
	const names = written.filter((file, i) => i < NEWEST || file.modified === cut).map((file) => file.name);
	const stored = await each(names, (name) => bucket.read(`snapshots/${name}`));
	await opened;
	const snapshots = names.map((name, i) => ({ name, ...reader.file(stored[i]) }));
	const latest = snapshots.reduce((a, b) => (a && ts(a.time) > ts(b.time) ? a : b), null);
	latestName = latest?.name ?? "";
	return latest;
}

// A newer version than the one on show, if a computer pushed one: the page
// moves to it, staying in the folder it was in while that still exists.
async function refresh() {
	const before = latestName;
	const latest = await newest();
	if (!latest || latest.name === before) return false;
	readIndexes();
	everything = undefined;
	const names = trail.slice(1).map((step) => step.name);
	trail = [{ name: "Files", tree: latest.tree }];
	for (const name of names) {
		const next = (await readTree(trail.at(-1).tree)).find((n) => n.name === name && n.type === "dir");
		if (!next) break;
		trail.push({ name, tree: next.subtree });
	}
	const have = new Set((await allFiles()).map((file) => `${file.where}/${file.name}`));
	pending = pending.filter((file) => !have.has(`${file.where}/${file.name}`));
	await sidebar();
	if ($("browser").hidden) return true;
	await (place ? openPlace(place) : open());
	return true;
}

// The folder on show, as a path in the account: "Work/Reports".
const folderPath = () =>
	trail
		.slice(1)
		.map((step) => step.name)
		.join("/");

// Send files to the account: each is signed with this session's key, sealed
// with the repository's, and left in the inbox beside it. One of the
// person's computers takes it in and syncs it, and then it shows here as
// any file does.
async function send(files, where = folderPath()) {
	if (!uploader || !where) throw new Error("Open one of your folders first. Then upload.");
	for (const file of files) {
		if (file.size > UPLOAD_LIMIT) throw new Error(`${file.name} is larger than ${human(UPLOAD_LIMIT)}. A browser cannot upload a file of this size.`);
	}
	const random = (n) => crypto.getRandomValues(new Uint8Array(n));
	const hex = (bytes) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
	let sent = 0;
	try {
		for (const file of files) {
			say(`Uploading ${file.name}…`);
			const content = new Uint8Array(await file.arrayBuffer());
			const sealed = reader.upload(uploader.seed, uploader.endorsement, `${where}/${file.name}`, file.lastModified, random(16), content);
			await bucket.put(`${uploader.inbox}/${hex(random(12))}`, sealed);
			pending.push(
				prepareNode({
					type: "file",
					name: file.name,
					where,
					size: file.size,
					mtime: new Date(file.lastModified).toISOString(),
					pending: true,
				}),
			);
			sent++;
		}
	} finally {
		// one read tells a computer something is waiting, even if a later file in the batch failed
		if (sent > 0) await bucket.put(`${uploader.inbox}/changed`, random(16));
	}
	show();
	say(`Uploaded ${sent} ${sent === 1 ? "file" : "files"}. ${sent === 1 ? "It shows" : "They show"} here after one of your computers receives ${sent === 1 ? "it" : "them"}.`);
	watchForVersion();
}

// After an upload, look for the version that has it: every so often, for a
// few minutes.
let watching = 0;
function watchForVersion() {
	const mine = ++watching;
	let tries = 0;
	const look = async () => {
		if (mine !== watching || !pending.length || ++tries > 40) return;
		try {
			await refresh();
		} catch {}
		setTimeout(look, 15_000);
	};
	setTimeout(look, 15_000);
}

// Where signing in lands, as iCloud's site does: what there is to open.
function home() {
	$("browser").hidden = true;
	$("home").hidden = false;
}
function leaveHome() {
	$("home").hidden = true;
	$("browser").hidden = false;
}

// Every file of the account, each with the folder it's in (`where`): read
// once, when a place that shows files from everywhere is first opened.
let everything;
function allFiles() {
	everything ??= filesUnder(trail[0].tree, "", true).catch((e) => {
		everything = undefined;
		throw e;
	});
	return everything;
}
async function filesUnder(tree, where, top = false) {
	const list = await readTree(tree);
	const here = top ? visible(list) : list;
	const files = here.filter((n) => n.type === "file").map((n) => ({ ...n, where }));
	const inside = await each(
		here.filter((n) => n.type === "dir"),
		(n) => filesUnder(n.subtree, where ? `${where}/${n.name}` : n.name),
		4,
	);
	return files.concat(...inside);
}

const PLACES = {
	recents: { title: "Recents", empty: "No files yet.", files: async () => (await allFiles()).toSorted(orders.date).slice(0, 200) },
	photos: {
		title: "Photos",
		empty: "No pictures in your synced folders.",
		files: async () => (await allFiles()).filter((n) => kindOf(n.name).kind === "image"),
	},
};

let navGen = 0;
async function openPlace(name) {
	const mine = ++navGen;
	place = name;
	placeSort = "date";
	say("Loading…");
	mark(`place:${name}`);
	$("path").replaceChildren(el("span", { textContent: PLACES[name].title }));
	$("items").replaceChildren();
	const files = await PLACES[name].files();
	if (navGen !== mine || place !== name) return;
	nodes = files;
	selected = null;
	$("filter").value = "";
	show();
}

// Omacloud's own files (settings, package lists) stay out of sight
const visible = (list) => list.filter((n) => n.name !== ".omacloud");

async function sidebar() {
	const top = visible(await readTree(trail[0].tree)).filter((n) => n.type === "dir");
	top.sort((a, b) => nameCollator.compare(a.name, b.name));
	const placeBtn = (name, go) => {
		const button = el("button", { type: "button" });
		button.append(folderTpl.content.cloneNode(true), el("span", { textContent: name }));
		button.dataset.name = name;
		button.addEventListener("click", () => act(go));
		return button;
	};
	const special = (name, drawing) => {
		const button = placeBtn(PLACES[name].title, () => openPlace(name));
		button.querySelector("svg").outerHTML = drawing;
		// a folder may be called Photos too
		button.dataset.name = `place:${name}`;
		return button;
	};
	$("sidebar").replaceChildren(
		special("recents", CLOCK),
		placeBtn("Browse", () => ((trail = trail.slice(0, 1)), open())),
		special("photos", PHOTO),
		el("h2", { textContent: "Folders" }),
		...top.map((n) => placeBtn(n.name, () => ((trail = [trail[0], { name: n.name, tree: n.subtree }]), open()))),
	);
}

// which of the sidebar's places is open
function mark(name) {
	for (const b of $("sidebar").querySelectorAll("button")) b.setAttribute("aria-current", b.dataset.name === name);
}

async function open() {
	const mine = ++navGen;
	place = null;
	say("Loading…");
	const loaded = visible(await readTree(trail[trail.length - 1].tree));
	if (navGen !== mine) return;
	nodes = loaded;
	selected = null;
	$("filter").value = "";
	mark(trail.length === 1 ? "Browse" : trail[1].name);
	$("path").replaceChildren(
		...trail.map((step, i) =>
			i === trail.length - 1
				? el("span", { textContent: step.name })
				: el("button", {
						type: "button",
						textContent: step.name,
						onclick: () => ((trail = trail.slice(0, i + 1)), act(open)),
					}),
		),
	);
	show();
}

const sizes = ["bytes", "KB", "MB", "GB", "TB"];
function human(bytes) {
	let i = 0;
	while (bytes >= 1000 && i < sizes.length - 1) (bytes /= 1000), i++;
	return `${i ? bytes.toFixed(1) : bytes} ${sizes[i]}`;
}
const when = (node) => node._when ?? (node.mtime ? dateFmt.format(new Date(node.mtime)) : "");

const orders = {
	name: (a, b) => nameCollator.compare(a.name, b.name),
	date: (a, b) => (b._ts ?? ts(b.mtime)) - (a._ts ?? ts(a.mtime)),
	size: (a, b) => (b.size || 0) - (a.size || 0),
};

// small pictures show themselves, a few at a time, once they scroll into view
const waiting = [];
let waitingHead = 0;
let drawing = 0;
async function drawNext() {
	while (drawing < 3 && waitingHead < waiting.length) {
		const { node, art } = waiting[waitingHead++];
		if (waitingHead === waiting.length) (waiting.length = 0), (waitingHead = 0);
		if (!art.isConnected) continue;
		drawing++;
		try {
			const key = node.content.join();
			if (!thumbs.has(key)) thumbs.set(key, URL.createObjectURL(await readFile(node)));
			if (art.isConnected) art.replaceChildren(el("img", { src: thumbs.get(key), alt: "", loading: "lazy", decoding: "async" }));
		} catch {}
		drawing--;
	}
}
const seen = new IntersectionObserver(
	(entries) => {
		for (const entry of entries) {
			if (!entry.isIntersecting) continue;
			seen.unobserve(entry.target);
			waiting.push({ node: entry.target.node, art: entry.target });
			drawNext();
		}
	},
	{ root: $("items"), rootMargin: "200px" },
);

function show() {
	const find = $("filter").value.trim().toLowerCase();
	// what was sent from here into this folder shows at once, as waiting
	const sent = place ? [] : pending.filter((file) => file.where === folderPath() && !nodes.some((n) => n.name === file.name));
	const shown = [...nodes, ...sent].filter((n) => !find || (n._lower ?? n.name.toLowerCase()).includes(find));
	// uploads go into a folder of the account, never beside them. Only a web
	// link brings an uploader, and an account in Google Drive has none: its
	// computers look in no inbox there, so no upload would arrive
	$("upload").hidden = !uploader || !!place || trail.length < 2;
	if (place) shown.sort(orders[placeSort]);
	else shown.sort((a, b) => (b.type === "dir") - (a.type === "dir") || orders[sort](a, b));
	shownNodes = shown;
	waiting.length = 0;
	waitingHead = 0;
	seen.disconnect();
	selectedRow = null;

	const items = $("items");
	const photos = place === "photos";
	// pictures are looked at, not listed; hide list toggle and toolbar download there
	items.className = photos ? "grid photos" : view;
	const toggle = $("as-grid").parentElement;
	if (toggle) toggle.hidden = photos;
	$("download").hidden = photos;
	$("as-grid").setAttribute("aria-pressed", view === "grid");
	$("as-list").setAttribute("aria-pressed", view === "list");
	$("sort").value = place ? placeSort : sort;
	items.replaceChildren(
		...shown.map((node, index) => {
			const art = el("div", { className: "art" });
			const folder = node.type === "dir";
			if (folder) art.append(folderTpl.content.cloneNode(true));
			else art.append(sheetNode(node._end ?? ending(node.name).slice(0, 4).toUpperCase()));
			if (!folder && (node._kind ?? kindOf(node.name).kind) === "image" && (node.size || 0) <= THUMB_LIMIT && node.content?.length) {
				art.node = node;
				seen.observe(art);
			}
			const detail = folder ? "" : node.pending ? "Waiting for a computer" : human(node.size || 0);
			// where a file from elsewhere is, or was
			const from = place ? node.where || "Files" : "";
			const row = el(
				"div",
				{ className: "item", role: "option" },
				art,
				el("div", { className: "name", textContent: node.name, title: from ? `${from}/${node.name}` : node.name }),
			);
			const date = when(node);
			if (view === "list" && place !== "photos") {
				row.append(el("div", { className: "detail when", textContent: date }));
				row.append(el("div", { className: "detail", textContent: from || detail, title: from }));
			} else {
				row.append(el("div", { className: "detail", textContent: from || detail || date }));
			}
			const isSelected = node === selected;
			row.setAttribute("aria-selected", isSelected);
			if (isSelected) selectedRow = row;
			if (node.pending) row.classList.add("pending");
			else row.dataset.index = String(index);
			return row;
		}),
	);
	if (!shown.length) {
		const nothing = place ? PLACES[place].empty : "This folder is empty.";
		items.append(el("p", { className: "empty", textContent: find ? "No item has that name." : nothing }));
	}
	$("download").disabled = !selected || selected.type !== "file";
	say(`${shown.length} ${shown.length === 1 ? "item" : "items"}`);
}

function choose(node, row) {
	selected = node;
	if (selectedRow && selectedRow !== row) selectedRow.setAttribute("aria-selected", false);
	row.setAttribute("aria-selected", true);
	selectedRow = row;
	$("download").disabled = node.type !== "file";
}

async function activate(node) {
	if (node.type === "dir") {
		trail.push({ name: node.name, tree: node.subtree });
		return open();
	}
	if (node.type === "file") return look(node);
}

function save(blob, name) {
	const link = el("a", { href: URL.createObjectURL(blob), download: name });
	link.click();
	setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
}

async function download(node) {
	const blob = await readFile(node, (done) => say(`Downloading ${node.name} (${Math.round(done * 100)}%)…`));
	save(blob, node.name);
	say(`Downloaded ${node.name}.`);
}

// a look at one file, over the folder, as Quick Look gives
let looking = null;
// the files on show that can be looked at, and where `node` is among them
function lookable(node) {
	const files = shownNodes.filter((n) => n.type === "file" && !n.pending);
	return { files, at: files.indexOf(node) };
}
// the file before or after the one looked at, as a gallery steps
function step(by) {
	if (!looking) return;
	const { files, at } = lookable(looking.node);
	const next = at < 0 ? null : files[at + by];
	if (!next) return;
	const row = $("items").querySelector(`[data-index="${shownNodes.indexOf(next)}"]`);
	if (row) (choose(next, row), row.scrollIntoView({ block: "nearest" }));
	act(() => look(next));
}
async function look(node) {
	const { kind } = kindOf(node.name);
	const body = $("look-body");
	const none = (words) => {
		const art = el("div", { className: "art" });
		art.append(sheetNode(node._end ?? ending(node.name).slice(0, 4).toUpperCase()));
		body.replaceChildren(el("div", { className: "none" }, art, el("p", { textContent: words })));
	};
	if (looking?.url) URL.revokeObjectURL(looking.url);
	looking = { node, url: null };
	const mine = looking;
	$("look-name").textContent = node.name;
	const { files, at } = lookable(node);
	$("look-count").textContent = files.length > 1 && at >= 0 ? `${at + 1} / ${files.length}` : "";
	$("look-prev").hidden = $("look-next").hidden = files.length < 2 || at < 0;
	$("look-prev").disabled = at <= 0;
	$("look-next").disabled = at >= files.length - 1;
	none(`${human(node.size || 0)} · ${when(node)}`);
	if (!$("look").open) $("look").showModal();
	if (kind === "other" || (node.size || 0) > LOOK_LIMIT) return;
	if (kind === "text" && (node.size || 0) > TEXT_LIMIT) return;

	none("Loading…");
	const blob = await readFile(node);
	if (looking !== mine) return;
	if (kind === "text") {
		const text = await blob.text();
		if (looking !== mine) return;
		return body.replaceChildren(el("pre", { textContent: text }));
	}
	mine.url = URL.createObjectURL(blob);
	const shows = {
		image: () => el("img", { src: mine.url, alt: node.name }),
		video: () => el("video", { src: mine.url, controls: true, autoplay: true }),
		audio: () => el("audio", { src: mine.url, controls: true, autoplay: true }),
		pdf: () => el("iframe", { src: mine.url, title: node.name }),
	};
	body.replaceChildren(shows[kind]());
}

async function act(work) {
	try {
		await work();
	} catch (e) {
		(!$("home").hidden ? $("home-status") : $("browser").hidden ? $("signin-status") : $("status")).textContent = e.message;
	}
}

// A web link: one of the person's computers left the web code in their
// bucket, sealed, for a few minutes, and the link says where and carries
// what opens it. Nothing is typed, and the address alone opens nothing later.
export async function follow({ seed, address }) {
	const status = (words) => ($("signin-status").textContent = words);
	const again = "Make a new link on your computer. Use Open on a Phone in Omacloud, or run omacloud web-link.";
	status("Opening your link…");
	let response;
	try {
		[, response] = await Promise.all([reader.load(), fetch(address, { cache: "no-store" })]);
	} catch {
		throw new Error("The bucket did not answer. Make sure that its CORS rule lets this site read it.");
	}
	if (!response.ok) throw new Error(`This link expired or was closed. ${again}`);
	let found;
	try {
		found = account(reader.unseal(seed, new Uint8Array(await response.arrayBuffer())));
	} catch {}
	if (!found) throw new Error(`This link is damaged. ${again}`);
	await connectAccount(found, found.upload);
}

// Delegated item clicks (avoids per-row listener closures; second click, including double-click, opens).
const itemOf = (event) => {
	const row = event.target.closest(".item[data-index]");
	return row ? { row, node: shownNodes[Number(row.dataset.index)] } : null;
};
$("items").addEventListener("click", (event) => {
	const hit = itemOf(event);
	if (!hit?.node) return;
	// a picture on the wall opens at one click, as in a gallery
	const opens = coarsePointer.matches || place === "photos" || hit.node === selected;
	choose(hit.node, hit.row);
	if (opens) act(() => activate(hit.node));
});

$("upload").addEventListener("click", () => $("files").click());
$("files").addEventListener("change", (event) => {
	const files = [...event.target.files];
	event.target.value = "";
	if (files.length) act(() => send(files));
});
const canDrop = () => uploader && !place && trail.length > 1;
$("items").addEventListener("dragover", (event) => {
	if (!canDrop()) return;
	event.preventDefault();
	$("items").classList.add("dropping");
});
$("items").addEventListener("dragleave", () => $("items").classList.remove("dropping"));
$("items").addEventListener("drop", (event) => {
	$("items").classList.remove("dropping");
	if (!canDrop()) return;
	event.preventDefault();
	const files = [...event.dataTransfer.files];
	if (files.length) act(() => send(files));
});
$("home-files").addEventListener("click", () => (leaveHome(), act(() => ((trail = trail.slice(0, 1)), open()))));
$("home-photos").addEventListener("click", () => (leaveHome(), act(() => openPlace("photos"))));
$("home-recents").addEventListener("click", () => (leaveHome(), act(() => openPlace("recents"))));
$("go-home").addEventListener("click", home);
$("look").addEventListener("close", () => {
	if (looking?.url) URL.revokeObjectURL(looking.url);
	looking = null;
	$("look-body").replaceChildren();
});
$("look-close").addEventListener("click", () => $("look").close());
$("look-prev").addEventListener("click", () => step(-1));
$("look-next").addEventListener("click", () => step(1));
$("look").addEventListener("keydown", (event) => {
	// in a video or a sound, the arrows seek
	if (event.target.closest("video, audio") || event.altKey || event.ctrlKey || event.metaKey) return;
	if (event.key === "ArrowLeft") step(-1);
	if (event.key === "ArrowRight") step(1);
});
// a click beside what's shown closes it
$("look-body").addEventListener("click", (event) => event.target === event.currentTarget && $("look").close());
$("look-download").addEventListener("click", () => looking && act(() => download(looking.node)));
// closing your files is a fresh page: nothing of the account outlasts it
$("lock").addEventListener("click", () => location.reload());
$("home-lock").addEventListener("click", () => location.reload());
$("filter").addEventListener("input", show);
$("sort").addEventListener("change", (event) => {
	if (place) placeSort = event.target.value;
	else (sort = event.target.value), keep("sort", sort);
	show();
});
$("as-grid").addEventListener("click", () => ((view = "grid"), keep("view", view), show()));
$("as-list").addEventListener("click", () => ((view = "list"), keep("view", view), show()));
$("download").addEventListener("click", () => selected && act(() => download(selected)));
$("items").addEventListener("keydown", (event) => {
	if (event.key === "Enter" && selected) act(() => activate(selected));
	if (event.key === "Backspace" && trail.length > 1) (trail.pop(), act(open));
});
// "/" focuses search inside the browser; Escape clears and leaves it
document.addEventListener("keydown", (event) => {
	if ($("browser").hidden || $("look").open || event.altKey || event.ctrlKey || event.metaKey) return;
	if (event.key === "/" && !event.target.closest("input, textarea, select")) {
		event.preventDefault();
		$("filter").focus();
	} else if (event.key === "Escape" && event.target === $("filter")) {
		if ($("filter").value) ($("filter").value = "", show());
		$("filter").blur();
	}
});
