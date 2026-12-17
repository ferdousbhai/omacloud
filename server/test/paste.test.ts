import assert from "node:assert/strict";
import { test } from "node:test";

// @ts-ignore: the browser page's own script, plain JavaScript
import { account, linked, pasted, recoveryCode } from "../../web/paste.js";

const printed = `# restore without omacloud: restic or rustic, this bucket and password
# (repository epoch 0)
AWS_ACCESS_KEY_ID='0123456789abcdef0123456789abcdef' AWS_SECRET_ACCESS_KEY='fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210' AWS_DEFAULT_REGION='auto' \\
  RESTIC_PASSWORD='omacloud-AAAA-BBBB-CCCC-DDDD' \\
  restic -r s3:https://0af9e0921b880657d84a6c07307f8aef.r2.cloudflarestorage.com/my-bucket/omacloud-e2 restore latest --target <dir>`;

const want = {
	endpoint: "https://0af9e0921b880657d84a6c07307f8aef.r2.cloudflarestorage.com",
	bucket: "my-bucket",
	root: "omacloud-e2",
	region: "auto",
	key: "0123456789abcdef0123456789abcdef",
	secret: "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
	password: "omacloud-AAAA-BBBB-CCCC-DDDD",
};

test("what omacloud export prints is read, however a terminal wrapped the copy", () => {
	assert.deepEqual(pasted(printed), want);
	// a copy from a narrow terminal: a break every few characters, anywhere
	for (const width of [80, 61, 37, 20]) {
		const wrapped = printed
			.split("\n")
			.flatMap((line) => line.match(new RegExp(`.{1,${width}}`, "g")) ?? [""])
			.join("\n");
		assert.deepEqual(pasted(wrapped), want, `wrapped at ${width}`);
	}
	// all on one line, as some terminals copy it
	assert.deepEqual(pasted(printed.replaceAll("\\\n", " ")), want);
	// export quotes only a value that needs it, and these don't
	const bare = printed.replaceAll("'", "");
	assert.deepEqual(pasted(bare), want);
	const wrapped = bare.split("\n").flatMap((line) => line.match(/.{1,23}/g) ?? [""]).join("\n");
	assert.deepEqual(pasted(wrapped), want);
});

test("a web code is read, whole or wrapped", () => {
	const code = `omacloud-web-${Buffer.from(JSON.stringify({ v: 1, ...want })).toString("base64url")}`;
	assert.deepEqual(pasted(code), want);
	assert.deepEqual(pasted(`  ${code.match(/.{1,40}/g)!.join("\n")}\n`), want);
	// a damaged one isn't half read
	assert.equal(pasted(code.slice(0, 60)), null);
	assert.equal(pasted("omacloud-web-e30"), null);
});

test("a web code carries the repository's key in place of its password", () => {
	const master = { mac: { k: "a2s=", r: "cjI=" }, encrypt: "ZQ==" };
	const { password: _, ...bucket } = want;
	const code = `omacloud-web-${Buffer.from(JSON.stringify({ v: 2, ...bucket, master })).toString("base64url")}`;
	assert.deepEqual(pasted(code), { ...bucket, password: "", master: JSON.stringify(master) });
	// only an object is a key
	assert.equal("master" in account({ ...want, master: "x" })!, false);
});

test("a web link is read from after the #", () => {
	const b64 = (text: string | Uint8Array) => Buffer.from(text).toString("base64url");
	const seed = new Uint8Array(32).map((_, i) => i);
	const address = "https://account.r2.cloudflarestorage.com/files/omacloud-links/ab12?X-Amz-Credential=key%2F20261113%2Fauto&X-Amz-Signature=00ff";
	assert.deepEqual(linked(`#link=${b64(seed)}.${b64(address)}`), { seed, address });
	assert.equal(linked(`#link=${b64("http://127.0.0.1:9000/files/x")}`), null);
	assert.ok(linked(`#link=${b64(seed)}.${b64("http://127.0.0.1:9000/files/x")}`));
	// only a bucket over https, a whole seed, and nothing that isn't an address
	for (const bad of ["http://example.com/x", "javascript:alert(1)", "file:///etc/passwd", "not an address"]) {
		assert.equal(linked(`#link=${b64(seed)}.${b64(bad)}`), null, bad);
	}
	assert.equal(linked(`#link=${b64(seed.slice(1))}.${b64(address)}`), null);
	assert.equal(linked(""), null);
	assert.equal(linked("#section"), null);
});

test("what a web link's code says may carry an upload key", () => {
	const said = { v: 1, ...want };
	assert.deepEqual(account(said), want);
	const seed = Buffer.alloc(32, 7).toString("base64url");
	const endorsement = { key: "aa", until: 5, device: "bb", sig: "cc" };
	const withKey = account({ ...said, upload: { inbox: "/omacloud-inbox/", seed, endorsement } });
	assert.equal(withKey?.upload?.inbox, "omacloud-inbox");
	assert.equal(withKey?.upload?.seed.length, 32);
	assert.deepEqual(JSON.parse(withKey!.upload!.endorsement), endorsement);
	// half of one is none
	assert.deepEqual(account({ ...said, upload: { inbox: "x", seed: "AAAA", endorsement } }), want);
	assert.deepEqual(account({ ...said, upload: { seed, endorsement } }), want);
});

test("a web code for an account in Dropbox names the token, not a bucket", () => {
	const said = { v: 1, endpoint: "", bucket: "", root: "", region: "", key: "", secret: "", password: "pw", dropbox: { app_key: "app", refresh_token: "tok", root: "/Omacloud" } };
	const code = `omacloud-web-${Buffer.from(JSON.stringify(said)).toString("base64url")}`;
	assert.deepEqual(pasted(code), { dropbox: { appKey: "app", refreshToken: "tok", root: "/Omacloud" }, password: "pw" });
	// without the token it's neither kind
	assert.equal(account({ ...said, dropbox: { app_key: "app" } }), null);
});

test("a web code for an account in Google Drive names the client and its token", () => {
	const master = { mac: { k: "a", r: "b" }, encrypt: "c" };
	const drive = { client_id: "client", refresh_token: "tok", root: "/Omacloud", token_url: "https://omacloud.computer/google/token" };
	const said = { v: 2, endpoint: "", bucket: "", root: "Omacloud", region: "", key: "", secret: "", master, gdrive: drive };
	const code = `omacloud-web-${Buffer.from(JSON.stringify(said)).toString("base64url")}`;
	// Omacloud's own client: no secret, its token renewed at the site
	assert.deepEqual(pasted(code), {
		gdrive: { clientId: "client", clientSecret: "", refreshToken: "tok", root: "/Omacloud", tokenUrl: "https://omacloud.computer/google/token", apiUrl: undefined },
		password: "",
		master: JSON.stringify(master),
	});
	// a client of the person's own, straight to Google, or a stand-in on this computer
	const own = account({ ...said, gdrive: { client_id: "mine", client_secret: "shh", refresh_token: "tok", root: "/Omacloud" } });
	assert.equal(own.gdrive.clientSecret, "shh");
	assert.equal(own.gdrive.tokenUrl, undefined);
	assert.equal(account({ ...said, gdrive: { ...drive, api_url: "http://127.0.0.1:9000" } }).gdrive.apiUrl, "http://127.0.0.1:9000/");
	// the token goes nowhere but https, and needs a client
	assert.equal(account({ ...said, gdrive: { ...drive, token_url: "http://example.com/token" } }), null);
	assert.equal(account({ ...said, gdrive: { ...drive, client_id: "" } }), null);
});

test("a 28-character recovery code is recognized and normalized", () => {
	assert.equal(recoveryCode("K7QM-2XDP-9TTW-H3CA-VN5R-8LGE-4YZB"), "k7qm2xdp9ttwh3cavn5r8lge4yzb");
	assert.equal(recoveryCode("  k7qm 2xdp 9ttw h3ca vn5r 8lge 4yzb  "), "k7qm2xdp9ttwh3cavn5r8lge4yzb");
	assert.equal(recoveryCode("too-short"), null);
	assert.equal(recoveryCode("omacloud-web-e30"), null);
	assert.equal(recoveryCode(printed), null);
});

test("anything else isn't taken for it", () => {
	assert.equal(pasted(""), null);
	assert.equal(pasted("hello"), null);
	// Dropbox's export goes through rclone, which the page can't use yet
	assert.equal(pasted("RESTIC_PASSWORD='x' restic -r rclone:dropbox:Apps/Omacloud restore latest"), null);
	assert.equal(pasted("restic -r s3:https://host.example restore latest"), null);
});

test("what an earlier code said for staying signed in is left out", () => {
	const got = account({ ...want, plan: "ab".repeat(32), browsers: "omacloud-browsers" });
	assert.equal("plan" in got, false);
	assert.equal("browsers" in got, false);
});
