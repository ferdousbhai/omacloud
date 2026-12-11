import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { test } from "node:test";

import { type Connector, type Paid, type Passkey, type Storage, type Store, type Subscriber, d1Store, paid } from "../src/paid.ts";

// What the site does for accounts (src/paid.ts), with a map for the database and stand-ins for Stripe and Cloudflare.

const site = "https://omacloud.computer";
const sha = async (words: string) => Buffer.from(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(words)));
const key = "a".repeat(64);
const id = (await sha(key)).toString("hex");

function memory(): Store {
	const subscribers = new Map<string, Subscriber>();
	const connectors = new Map<string, Connector>();
	const passkeys = new Map<string, Passkey>();
	const storage = new Map<string, Storage>();
	return {
		storage: async (i) => storage.get(i) ?? null,
		storageOf: async (a) => [...storage.values()].find((s) => s.account === a) ?? null,
		endedStorage: async () => [...storage.values()].filter((s) => s.ended > 0),
		putStorage: async (s) => void storage.set(s.subscriber, s),
		dropStorage: async (i) => {
			if (storage.get(i)?.ended) storage.delete(i);
		},
		subscriber: async (i) => subscribers.get(i) ?? null,
		bySubscription: async (s) => [...subscribers.values()].find((x) => x.subscription === s) ?? null,
		putSubscriber: async (s) => void subscribers.set(s.id, s),
		connectors: async (i) => [...connectors.values()].filter((c) => c.subscriber === i),
		putConnector: async (c) => void connectors.set(`${c.subscriber}/${c.name}`, c),
		dropConnector: async (i, name) => void connectors.delete(`${i}/${name}`),
		passkey: async (c) => passkeys.get(c) ?? null,
		passkeyCount: async (i) => [...passkeys.values()].filter((k) => k.subscriber === i).length,
		putPasskey: async (k) => void passkeys.set(k.credential, k),
		dropPasskeys: async (i, credential) => {
			for (const k of [...passkeys.values()]) if (k.subscriber === i && (!credential || k.credential === credential)) passkeys.delete(k.credential);
		},
	};
}

// What was asked of Stripe and Cloudflare, and plausible answers.
function tier() {
	const asked: { url: string; method: string; body: unknown }[] = [];
	let keys = 0;
	let bucketMade = 0;
	// whether R2 has finished emptying an ended bucket, and how much it reports stored
	const emptied = { value: false };
	const storedBytes = { payload: 41e9, metadata: 1e9 };
	const net = (async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		asked.push({ url, method: init?.method ?? "GET", body: init?.body });
		if (url.endsWith("/checkout/sessions")) return Response.json({ url: "https://checkout.stripe.com/c/pay/one" });
		if (url.endsWith("/billing_portal/sessions")) return Response.json({ url: "https://billing.stripe.com/p/one" });
		if (url.includes("/v1/subscriptions/")) return Response.json({ id: "sub_1", items: { data: [{ id: "si_1" }] } });
		if (url.endsWith("/workers/subdomain")) return Response.json({ success: true, result: { subdomain: "omacloud" } });
		if (url.includes("/workers/scripts/")) return Response.json({ success: true, result: {} });
		// R2 and its keys, as storage.ts asks for them
		if (url.endsWith("/graphql")) {
			return Response.json({
				data: {
					viewer: {
						accounts: [
							{
								stored: [{ max: { payloadSize: storedBytes.payload, metadataSize: storedBytes.metadata } }],
								asked: [{ sum: { requests: 700 } }, { sum: { requests: 300 } }],
							},
						],
					},
				},
			});
		}
		if (url.includes("/tokens/permission_groups")) return Response.json({ success: true, result: [{ id: "group-rw", name: "Workers R2 Storage Bucket Item Write" }] });
		if (url.endsWith("/tokens") && init?.method === "POST") return Response.json({ success: true, result: { id: `key-${++keys}`, value: "token value" } });
		if (url.includes("/tokens/") && init?.method === "DELETE") return Response.json({ success: true, result: {} });
		if (url.endsWith("/r2/buckets") && init?.method === "POST") return bucketMade++ ? Response.json({ success: false, errors: [{ message: "exists" }] }, { status: 409 }) : Response.json({ success: true, result: {} });
		if (/\/r2\/buckets\/[^/]+$/.test(url) && init?.method === "DELETE") return emptied.value ? Response.json({ success: true, result: {} }) : Response.json({ success: false, errors: [{ message: "not empty" }] }, { status: 409 });
		if (url.includes("/r2/buckets/")) return Response.json({ success: true, result: {} });
		return new Response("{}", { status: 404 });
	}) as typeof fetch;
	const p: Paid = {
		store: memory(),
		site,
		stripeKey: "sk_test",
		stripeWebhookSecret: "whsec",
		stripeProduct: "prod_one",
		secret: "challenge secret",
		cloud: { token: "cf", account: "acct", module: async (name) => new TextEncoder().encode(`// ${name}`).buffer as ArrayBuffer },
		fetch: net,
		now: () => 1_800_000_000,
	};
	return { p, asked, emptied, storedBytes };
}

const said = async (r: Response) => (await r.json()) as any;
const call = (p: Paid, path: string, init: RequestInit & { key?: string } = {}) =>
	paid(p, new Request(site + path, { ...init, headers: { ...(init.key ? { authorization: `Bearer ${init.key}` } : {}), ...(init.headers as object) } })) as Promise<Response>;

function fromStripe(p: Paid, type: string, object: object, secret = p.stripeWebhookSecret) {
	const body = JSON.stringify({ type, data: { object } });
	const t = p.now();
	const v1 = createHmac("sha256", secret).update(`${t}.${body}`).digest("hex");
	return call(p, "/api/stripe", { method: "POST", body, headers: { "stripe-signature": `t=${t},v1=${v1}` } });
}
const subscribe = (p: Paid) => fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1" });
const settings = JSON.stringify({ v: 2, sealed: "c2VhbGVk", folders: ["Notes"], write: true, secret: "s", passphrase_hash: "h" });

test("subscribing goes to Stripe's checkout, and only Stripe says who has paid", async () => {
	const { p, asked } = tier();
	p.buckets = { token: "r2", account: "acct" };
	assert.equal(await paid(p, new Request(`${site}/privacy`)), null);
	const sent = await call(p, `/subscribe/${id}`);
	assert.equal(sent.status, 303);
	assert.equal(sent.headers.get("location"), "https://checkout.stripe.com/c/pay/one");
	const checkout = asked[0].body as URLSearchParams;
	assert.equal(checkout.get("client_reference_id"), id);
	assert.equal(checkout.get("line_items[0][price_data][product]"), "prod_one");
	// storage by default: 100 GB, $3.99 a month
	assert.equal(checkout.get("line_items[0][price_data][unit_amount]"), "399");
	assert.equal(checkout.get("metadata[plan]"), "100gb");
	assert.equal(checkout.get("line_items[0][price_data][currency]"), "usd");
	assert.equal(checkout.get("line_items[0][price_data][recurring][interval]"), "month");
	assert.equal(checkout.get("subscription_data[metadata][subscriber]"), id);
	// the payment page itself says what ends with the subscription
	assert.match(checkout.get("custom_text[submit][message]") ?? "", /storage is deleted/);
	// the connector alone is sold no more
	assert.equal((await call(p, `/subscribe/${id}?plan=connector`)).status, 404);
	// a promotion code is taken, and with nothing to pay no card is asked for
	assert.equal(checkout.get("allow_promotion_codes"), "true");
	assert.equal(checkout.get("payment_method_collection"), "if_required");
	// an address that isn't one is that, subscribed or not
	assert.equal((await call(p, "/api/nothing", { key })).status, 404);

	assert.deepEqual(await said(await call(p, "/api/subscription", { key })), { active: false, status: "none", until: 0, plan: "none", storage: 0, connectors: [], passkeys: 0 });
	assert.equal((await call(p, "/api/subscription")).status, 401);
	// a notice anyone could send does nothing
	assert.equal((await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "c", subscription: "s" }, "guess")).status, 400);
	assert.equal((await said(await call(p, "/api/subscription", { key }))).active, false);

	assert.equal((await subscribe(p)).status, 200);
	await fromStripe(p, "customer.subscription.updated", { id: "sub_1", status: "active", items: { data: [{ current_period_end: 1_802_000_000 }] } });
	const now = await said(await call(p, "/api/subscription", { key }));
	assert.equal(now.active, true);
	assert.equal(now.until, 1_802_000_000);
	// once paid, the same address goes nowhere near checkout
	assert.equal((await call(p, `/subscribe/${id}`)).headers.get("location"), `${site}/subscribed`);
	assert.equal((await said(await call(p, "/api/portal", { method: "POST", key }))).url, "https://billing.stripe.com/p/one");
});

test("a subscriber's connector runs here, with its keys sealed, until they stop paying", async () => {
	const { p, asked } = tier();
	const put = (body: string, k = key) => call(p, "/api/connectors/agents", { method: "PUT", body, key: k });
	assert.equal((await put(settings)).status, 402);
	await subscribe(p);
	// keys this could read are never taken
	assert.equal((await put(JSON.stringify({ ...JSON.parse(settings), key: { encrypt: "x" } }))).status, 400);
	assert.equal((await put(JSON.stringify({ folders: [] }))).status, 400);
	assert.equal((await put("x".repeat(6000))).status, 400);
	assert.equal(asked.filter((a) => a.url.includes("cloudflare")).length, 0);

	const made = await put(settings);
	const script = `oc-${id.slice(0, 16)}-agents`;
	assert.deepEqual(await made.json(), { url: `https://${script}.omacloud.workers.dev` });
	const upload = asked.find((a) => a.method === "PUT" && a.url.endsWith(`/accounts/acct/workers/scripts/${script}`));
	const form = upload?.body as FormData;
	const metadata = JSON.parse(await (form.get("metadata") as File).text());
	assert.equal(metadata.main_module, "worker.js");
	assert.deepEqual(metadata.bindings, [{ type: "secret_text", name: "OMACLOUD", text: settings }]);
	assert.equal((form.get("omacloud_web.wasm") as File).type, "application/wasm");
	assert.equal((form.get("files.js") as File).type, "application/javascript+module");
	assert.deepEqual((await said(await call(p, "/api/subscription", { key }))).connectors, [{ name: "agents", url: `https://${script}.omacloud.workers.dev` }]);
	// another subscription's key reaches none of it
	assert.deepEqual((await said(await call(p, "/api/subscription", { key: "b".repeat(64) }))).connectors, []);

	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	assert.ok(asked.some((a) => a.method === "DELETE" && a.url.endsWith(`/workers/scripts/${script}`)));
	const after = await said(await call(p, "/api/subscription", { key }));
	assert.equal(after.active, false);
	assert.deepEqual(after.connectors, []);
});

// A passkey as a browser makes one, and its proof of a challenge.
async function passkey() {
	const pair = (await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"])) as CryptoKeyPair;
	const b64 = (bytes: ArrayBuffer | Uint8Array) => Buffer.from(bytes as ArrayBuffer).toString("base64url");
	const public_key = b64((await crypto.subtle.exportKey("spki", pair.publicKey)) as ArrayBuffer);
	const der = (raw: Uint8Array) => {
		const int = (n: Uint8Array) => {
			let i = 0;
			while (i < n.length - 1 && n[i] === 0) i++;
			const digits = n[i] & 0x80 ? [0, ...n.subarray(i)] : [...n.subarray(i)];
			return [0x02, digits.length, ...digits];
		};
		const body = [...int(raw.subarray(0, 32)), ...int(raw.subarray(32))];
		return new Uint8Array([0x30, body.length, ...body]);
	};
	const prove = async (challenge: string, origin = site, host = "omacloud.computer") => {
		const client = new TextEncoder().encode(JSON.stringify({ type: "webauthn.get", challenge, origin }));
		const auth = new Uint8Array([...(await sha(host)), 0x05, 0, 0, 0, 1]);
		const over = new Uint8Array([...auth, ...new Uint8Array(await crypto.subtle.digest("SHA-256", client))]);
		const signature = der(new Uint8Array(await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, pair.privateKey, over)));
		return { credential: "cred-one", authenticator_data: b64(auth), client_data: b64(client), signature: b64(signature) };
	};
	return { public_key, prove };
}

test("a passkey gets back what it sealed, and nothing else does; it needs no subscription", async () => {
	const { p } = tier();
	const mine = await passkey();
	const keep = (k = key) =>
		call(p, "/api/passkeys", { method: "POST", key: k, body: JSON.stringify({ credential: "cred-one", public_key: mine.public_key, alg: -7, sealed: "c2VhbGVkLW5vdGU" }) });
	assert.equal((await keep()).status, 200);
	// nobody else takes over a passkey that's kept, and it needs a key to keep one
	assert.equal((await keep("b".repeat(64))).status, 409);
	assert.equal((await call(p, "/api/passkeys", { method: "POST", body: "{}" })).status, 401);

	const challenge = async () => (await said(await call(p, "/api/passkeys/challenge", { method: "POST" }))).challenge as string;
	const open = (proof: object) => call(p, "/api/passkeys/open", { method: "POST", body: JSON.stringify(proof) });
	const opened = await open(await mine.prove(await challenge()));
	assert.deepEqual(await opened.json(), { sealed: "c2VhbGVkLW5vdGU" });

	// a challenge this didn't make, another site's proof, another passkey's, and an old one
	assert.equal((await open(await mine.prove(Buffer.from("1900000000.aa.bb").toString("base64url")))).status, 403);
	assert.equal((await open(await mine.prove(await challenge(), "https://elsewhere.example"))).status, 403);
	assert.equal((await open(await mine.prove(await challenge(), site, "elsewhere.example"))).status, 403);
	assert.equal((await open(await (await passkey()).prove(await challenge()))).status, 403);
	assert.equal((await open({ ...(await mine.prove(await challenge())), credential: "nobody" })).status, 403);
	const old = await challenge();
	const later: Paid = { ...p, now: () => p.now() + 600 };
	assert.equal((await paid(later, new Request(`${site}/api/passkeys/open`, { method: "POST", body: JSON.stringify(await mine.prove(old)) })))?.status, 403);

	// a subscription coming and going leaves it be; its owner forgets it
	await subscribe(p);
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	assert.equal((await open(await mine.prove(await challenge()))).status, 200);
	assert.equal((await call(p, "/api/passkeys/cred-one", { method: "DELETE", key })).status, 200);
	assert.equal((await open(await mine.prove(await challenge()))).status, 403);
	// only so many are kept for one account
	for (const n of [1, 2, 3, 4, 5]) await p.store.putPasskey({ credential: `c${n}`, subscriber: id, public_key: mine.public_key, alg: -7, sealed: "eA" });
	assert.equal((await keep()).status, 409);
});

test("a plan with storage gets a bucket of its own and its key, once, until the subscription ends", async () => {
	// without the means to make buckets, no such plan is sold and nothing answers
	const bare = tier().p;
	assert.equal((await call(bare, `/subscribe/${id}?plan=100gb`)).status, 404);
	await fromStripe(bare, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	assert.equal((await call(bare, "/api/storage", { method: "POST", key })).status, 404);

	const { p, asked, emptied, storedBytes } = tier();
	p.buckets = { token: "r2", account: "acct" };
	assert.equal((await call(p, `/subscribe/${id}?plan=2tb`)).status, 404);
	assert.equal((await call(p, `/subscribe/${id}?plan=100gb`)).status, 303);
	const checkout = asked[0].body as URLSearchParams;
	assert.equal(checkout.get("success_url"), `${site}/subscribed?plan=100gb`);
	assert.equal((await call(p, `/subscribe/${id}?plan=500gb`)).status, 303);
	assert.equal((asked[1].body as URLSearchParams).get("line_items[0][price_data][unit_amount]"), "999");

	// the connector's plan, which a subscription from before may have, has no storage
	await subscribe(p);
	assert.equal((await said(await call(p, "/api/subscription", { key }))).plan, "connector");
	assert.equal((await call(p, "/api/storage", { method: "POST", key })).status, 402);

	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	const standing = await said(await call(p, "/api/subscription", { key }));
	assert.equal(standing.plan, "100gb");
	assert.equal(standing.storage, 100e9);
	assert.deepEqual(await said(await call(p, "/api/storage", { key })), { bucket: null, endpoint: "https://acct.r2.cloudflarestorage.com", quota: 100e9, used: 0, requests: 0 });

	const bucket = `omacloud-${id.slice(0, 32)}`;
	const made = await said(await call(p, "/api/storage", { method: "POST", key }));
	assert.deepEqual(made, {
		bucket,
		endpoint: "https://acct.r2.cloudflarestorage.com",
		region: "auto",
		access_key_id: "key-1",
		secret_access_key: (await sha("token value")).toString("hex"),
		quota: 100e9,
	});
	// how full it is and what it was asked this month, as Cloudflare counts them for that bucket
	assert.deepEqual(await said(await call(p, "/api/storage", { key })), { bucket, endpoint: "https://acct.r2.cloudflarestorage.com", quota: 100e9, used: 42e9, requests: 1000 });
	assert.equal(JSON.parse(asked.find((a) => a.url.endsWith("/graphql"))?.body as string).variables.bucket, bucket);
	// its key reaches that bucket and no other, and the browser page may read it
	const token = JSON.parse(asked.find((a) => a.url.endsWith("/tokens") && a.method === "POST")?.body as string);
	assert.deepEqual(token.policies, [{ effect: "allow", permission_groups: [{ id: "group-rw" }], resources: { [`com.cloudflare.edge.r2.bucket.acct_default_${bucket}`]: "*" } }]);
	const cors = JSON.parse(asked.find((a) => a.url.endsWith(`/r2/buckets/${bucket}/cors`))?.body as string);
	assert.deepEqual(cors.rules[0].allowed.origins, [site]);
	// the key's id is kept, to take it back by; its secret isn't
	assert.deepEqual(await p.store.storage(id), { subscriber: id, bucket, key: "key-1", previous: null, ended: 0, account: null, sealed: null });

	// the computer leaves this account's key here sealed, under the account in the bucket: what the recovery code gets back in with
	const account = "c".repeat(64);
	const leave = (k: string, body: object) => call(p, "/api/recovery", { method: "PUT", key: k, body: JSON.stringify(body) });
	assert.equal((await call(p, `/api/recovery/${account}`)).status, 404);
	assert.equal((await leave(key, { account, sealed: "not base64 url!" })).status, 400);
	assert.equal((await leave(key, { account, sealed: "c2VhbGVkLWtleQ" })).status, 200);
	assert.deepEqual(await said(await call(p, `/api/recovery/${account}`)), { sealed: "c2VhbGVkLWtleQ" });
	assert.equal((await call(p, `/api/recovery/${"d".repeat(64)}`)).status, 404);

	// a bigger plan, on the same subscription: Stripe is told the new price for its one item
	const change = (plan: string) => call(p, "/api/plan", { method: "POST", key, body: JSON.stringify({ plan }) });
	assert.equal((await change("2tb")).status, 404);
	assert.deepEqual(await said(await change("100gb")), { plan: "100gb", changed: false });
	assert.deepEqual(await said(await change("500gb")), { plan: "500gb", changed: true, cents: 999, storage: 500e9 });
	const told = asked.filter((a) => a.url.endsWith("/v1/subscriptions/sub_1") && a.method === "POST").at(-1)?.body as URLSearchParams;
	assert.equal(told.get("items[0][id]"), "si_1");
	assert.equal(told.get("items[0][price_data][unit_amount]"), "999");
	assert.equal(told.get("metadata[plan]"), "500gb");
	assert.equal((await said(await call(p, "/api/subscription", { key }))).storage, 500e9);
	// what Stripe then says about the subscription leaves the plan as it is
	await fromStripe(p, "customer.subscription.updated", { id: "sub_1", status: "active", items: { data: [{ current_period_end: 1_802_000_000 }] } });
	assert.equal((await said(await call(p, "/api/subscription", { key }))).plan, "500gb");
	// refuses a downgrade below what is currently stored, and allows it once usage fits
	storedBytes.payload = 150e9;
	const full = await change("100gb");
	assert.equal(full.status, 409);
	assert.equal((await said(full)).error.code, "too_full");
	storedBytes.payload = 41e9;
	assert.equal((await change("100gb")).status, 200);
	// nor back to the connector alone, which isn't sold
	assert.equal((await change("connector")).status, 404);
	assert.equal((await call(p, "/api/plan", { method: "POST", key: "b".repeat(64), body: JSON.stringify({ plan: "100gb" }) })).status, 402);

	// asked again (set up anew from the recovery code): a new key. The one before still works, for the computers that hold it; the one before that goes
	assert.equal((await said(await call(p, "/api/storage", { method: "POST", key }))).access_key_id, "key-2");
	assert.ok(!asked.some((a) => a.url.endsWith("/tokens/key-1") && a.method === "DELETE"));
	assert.equal((await said(await call(p, "/api/storage", { method: "POST", key }))).access_key_id, "key-3");
	assert.ok(asked.some((a) => a.url.endsWith("/tokens/key-1") && a.method === "DELETE"));
	assert.deepEqual(await said(await call(p, `/api/recovery/${account}`)), { sealed: "c2VhbGVkLWtleQ" });
	// another account's key gets nothing of it
	assert.equal((await call(p, "/api/storage", { method: "POST", key: "b".repeat(64) })).status, 402);

	// the subscription ends: the key is taken back and R2 told to empty the bucket
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	for (const k of ["key-2", "key-3"]) assert.ok(asked.some((a) => a.url.endsWith(`/tokens/${k}`) && a.method === "DELETE"), k);
	assert.equal((await call(p, `/api/recovery/${account}`)).status, 404);
	const emptying = asked.filter((a) => a.url.endsWith(`/r2/buckets/${bucket}/lifecycle`)).at(-1);
	assert.equal(JSON.parse(emptying?.body as string).rules[0].deleteObjectsTransition.condition.type, "Age");
	assert.equal((await call(p, "/api/storage", { method: "POST", key })).status, 402);
	// the bucket goes once it's empty, the next time Stripe says anything
	assert.equal((await p.store.storage(id))?.ended, p.now());
	emptied.value = true;
	await fromStripe(p, "customer.subscription.updated", { id: "sub_none", status: "active" });
	assert.equal(await p.store.storage(id), null);
});

test("d1Store initializes schema once across requests and counts passkeys in SQL", async () => {
	let batches = 0;
	const queries: string[] = [];
	const db = {
		batch: async (stmts: unknown[]) => {
			batches++;
			return stmts.map(() => ({ success: true }));
		},
		prepare: (sql: string) => ({
			bind: (..._args: unknown[]) => ({
				first: async () => {
					queries.push(sql);
					return sql.includes("COUNT(*)") ? { n: 3 } : null;
				},
				all: async () => {
					queries.push(sql);
					return { results: [] };
				},
				run: async () => {
					queries.push(sql);
					return { success: true };
				},
			}),
			run: async () => ({ success: true }),
		}),
	} as unknown as D1Database;

	assert.equal(await d1Store(db).passkeyCount("sub-1"), 3);
	assert.equal(await d1Store(db).subscriber("sub-1"), null);
	assert.equal(batches, 1);
	assert.ok(queries.some((q) => q.includes("SELECT COUNT(*) AS n FROM passkeys")));
});

test("stale webhook for an old subscription does not cancel a newer active subscription", async () => {
	const { p, asked } = tier();
	p.buckets = { token: "r2", account: "acct" };
	await fromStripe(p, "checkout.session.completed", {
		client_reference_id: id,
		customer: "cus_1",
		subscription: "sub_new",
		metadata: { plan: "100gb" },
	});
	await call(p, "/api/storage", { method: "POST", key });
	// A delayed deleted webhook for an old subscription that carries the same subscriber metadata
	await fromStripe(p, "customer.subscription.deleted", {
		id: "sub_old",
		status: "canceled",
		metadata: { subscriber: id },
	});
	const standing = await said(await call(p, "/api/subscription", { key }));
	assert.equal(standing.active, true);
	assert.equal(standing.plan, "100gb");
	assert.equal((await p.store.storage(id))?.ended, 0);
	assert.ok(!asked.some((a) => a.url.includes("/tokens/") && a.method === "DELETE"));
});

test("a subscriber back before their old bucket is swept keeps it", async () => {
	const { p, asked, emptied } = tier();
	p.buckets = { token: "r2", account: "acct" };
	const bucket = `omacloud-${id.slice(0, 32)}`;
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	await call(p, "/api/storage", { method: "POST", key });
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	assert.ok((await p.store.storage(id))?.ended);
	// R2 has emptied it by the time they subscribe again: the checkout's own sweep leaves it, and their storage, alone
	emptied.value = true;
	const back = asked.length;
	const deleted = () => asked.slice(back).some((a) => a.url.endsWith(`/r2/buckets/${bucket}`) && a.method === "DELETE");
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_2", metadata: { plan: "100gb" } });
	assert.ok(!deleted());
	assert.equal((await said(await call(p, "/api/storage", { method: "POST", key }))).bucket, bucket);
	// and later sweeps never take the bucket in use, nor its row
	await fromStripe(p, "customer.subscription.updated", { id: "sub_2", status: "active" });
	assert.ok(!deleted());
	assert.equal((await p.store.storage(id))?.ended, 0);
});
