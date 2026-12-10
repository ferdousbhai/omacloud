// Omacloud in a browser: lightweight sign-in entry. The file browser,
// storage clients, and WebAssembly reader load only when opening an account.

import { linked, pasted } from "./paste.js";
import { anywhereAble, kept } from "./kept.js";

const $ = (id) => document.getElementById(id);
const status = (words) => ($("signin-status").textContent = words);

let browserMod;
const loadBrowser = () =>
	(browserMod ??= import("./browser.js").catch((e) => {
		browserMod = undefined;
		throw e;
	}));

async function run(work) {
	try {
		await work();
	} catch (e) {
		status(e.message);
	}
}

const fill = (form, found) => {
	for (const [name, value] of Object.entries(found)) if (form.elements[name]) form.elements[name].value = value || "";
};

$("pasted").addEventListener("input", (event) => {
	const text = event.target.value.trim();
	const found = pasted(text);
	const form = $("connect");
	if (!found) {
		status(text ? "This is not a web code. Paste all the text that omacloud web-code prints, or enter the values by hand." : "");
		return;
	}
	fill(form, found);
	loadBrowser();
	// a Dropbox has nothing more to enter: open it
	if (found.dropbox) {
		return found.password
			? run(async () => (await loadBrowser()).connectAccount(found, form))
			: status("Found your Dropbox, but the password is missing. Paste the full code.");
	}
	const missing = !found.key || !found.secret || !found.password;
	status(
		missing
			? `Found ${found.bucket}, but its key or the password is missing. Paste the full code.`
			: `Found ${found.bucket} at ${new URL(found.endpoint).host}. Press Open.`,
	);
});

// a field left empty while they're folded away: show them
$("connect").addEventListener("invalid", () => ($("byhand").open = true), true);
$("connect").addEventListener("submit", (event) => {
	event.preventDefault();
	const fromPaste = pasted($("pasted").value.trim());
	run(async () => (await loadBrowser()).connectForm(event.target, fromPaste));
});

// Warm the browser module on first sign-in interaction so click/passkey is instant.
const warm = () => void loadBrowser();
$("connect").addEventListener("pointerdown", warm, { once: true, passive: true });
$("connect").addEventListener("focusin", warm, { once: true, passive: true });

$("kept-open").addEventListener("click", () => run(async () => (await loadBrowser()).openKept()));
$("kept-forget").addEventListener("click", () => run(async () => (await loadBrowser()).forget()));
$("passkey").hidden = !anywhereAble();
$("passkey").addEventListener("click", () => run(async () => (await loadBrowser()).openAnywhere()));
$("kept-other").addEventListener("click", () => (($("fresh").hidden = false), ($("kept-other").hidden = true)));

let copyReset;
$("install-copy").addEventListener("click", async () => {
	try {
		await navigator.clipboard.writeText($("install-command").textContent);
		$("install-copy").textContent = "Copied";
		clearTimeout(copyReset);
		copyReset = setTimeout(() => ($("install-copy").textContent = "Copy"), 2000);
	} catch {
		status("Could not copy the install command.");
	}
});

// The link is taken out of the address at once, so it isn't left on show or
// kept as this page's address in the tab's history.
const link = linked(location.hash);
if (location.hash) history.replaceState(null, "", location.pathname + location.search);
if (link) run(async () => (await loadBrowser()).follow(link));
else {
	// a device that stays signed in: a passkey's opens at a press, as it has
	// to ask; one this browser holds the key to opens by itself
	const here = await kept();
	if (here) {
		// one thing to press; the codes are a press away
		$("kept").hidden = false;
		$("fresh").hidden = true;
		$("kept-words").textContent =
			here.lock === "passkey" ? "This device stays signed in. Use your fingerprint or face to open your files." : "This device stays signed in.";
		loadBrowser();
		if (here.lock === "device") run(async () => (await loadBrowser()).openKept());
	}
}
// another link followed in this same tab: start afresh with it
addEventListener("hashchange", () => linked(location.hash) && location.reload());
