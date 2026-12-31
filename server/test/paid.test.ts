import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";

import { type Paid, ROTATION_COOLDOWN, type Storage, type Store, type Subscriber, d1Store, daily, network, paid } from "../src/paid.ts";

// What the site does for accounts (src/paid.ts), with a map for the database and stand-ins for Stripe and Cloudflare's R2.

const site = "https://omacloud.computer";
const sha = async (words: string) => Buffer.from(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(words)));
const key = "a".repeat(64);
const id = (await sha(key)).toString("hex");

// `given`: the free buckets each network was given, as the store keeps them
function memory(given: { address: string; at: number; token?: string }[] = []): Store {
	const subscribers = new Map<string, Subscriber>();
	const storage = new Map<string, Storage>();
	let nextFreeId = 1;
	return {
		inUse: async () =>
			[...storage.values()]
				.filter((s) => !s.ended && !s.overdrawn)
				.map((s) => ({ ...s, status: subscribers.get(s.subscriber)?.status ?? null, plan: subscribers.get(s.subscriber)?.plan ?? null })),
		freeGiven: async (address, since) => given.filter((g) => g.address === address && g.at > since).length,
		freeGivenTotal: async (since) => given.filter((g) => g.at > since).length,
		noteFree: async (address, at) => void given.push({ address, at }),
		reserveFree: async (address, at, since, netLimit, globalLimit) => {
			const netCount = given.filter((g) => g.address === address && g.at > since).length;
			if (netCount >= netLimit) return { ok: false, reason: "too_many" };
			const totalCount = given.filter((g) => g.at > since).length;
			if (totalCount >= globalLimit) return { ok: false, reason: "free_paused" };
			const token = String(nextFreeId++);
			given.push({ address, at, token });
			return { ok: true, token };
		},
		releaseFree: async (token) => {
			const idx = given.findIndex((g) => g.token === token);
			if (idx >= 0) given.splice(idx, 1);
		},
		forgetFree: async (before) => {
			given.splice(0, given.length, ...given.filter((g) => g.at > before));
		},
		storage: async (i) => storage.get(i) ?? null,
		storageOf: async (a) => [...storage.values()].find((s) => s.account === a) ?? null,
		storageByBucket: async (b) => [...storage.values()].find((s) => s.bucket === b) ?? null,
		endedStorage: async () => [...storage.values()].filter((s) => s.ended > 0),
		putStorage: async (s) => void storage.set(s.subscriber, s),
		createStorage: async (s) => {
			if (storage.has(s.subscriber)) return false;
			storage.set(s.subscriber, s);
			return true;
		},
		rotateStorage: async (subscriber, expected, next) => {
			const cur = storage.get(subscriber);
			if (!cur || cur.key !== expected.key || cur.ended !== expected.ended || (cur.overdrawn ?? 0) !== expected.overdrawn) {
				return false;
			}
			storage.set(subscriber, next);
			return true;
		},
		dropStorage: async (i) => {
			if (storage.get(i)?.ended) storage.delete(i);
		},
		subscriber: async (i) => subscribers.get(i) ?? null,
		bySubscription: async (s) => [...subscribers.values()].find((x) => x.subscription === s) ?? null,
		putSubscriber: async (s) => void subscribers.set(s.id, s),
	};
}

// What was asked of Stripe and Cloudflare, and plausible answers.
function tier() {
	const asked: { url: string; method: string; body: unknown }[] = [];
	let keys = 0;
	let bucketMade = 0;
	// whether R2 has finished emptying an ended bucket, and how much it reports stored: in every bucket, or in those
	// `held` names
	const emptied = { value: false };
	const storedBytes = { payload: 41e9, metadata: 1e9 };
	const held = new Map<string, number>();
	const reqCounts = new Map<string, number>();
	const given: { address: string; at: number }[] = [];
	const clock = { now: 1_800_000_000 };
	const net = (async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		asked.push({ url, method: init?.method ?? "GET", body: init?.body });
		if (url.endsWith("/checkout/sessions")) return Response.json({ url: "https://checkout.stripe.com/c/pay/one" });
		if (url.endsWith("/billing_portal/sessions")) return Response.json({ url: "https://billing.stripe.com/p/one" });
		if (url.includes("/v1/subscriptions/")) return Response.json({ id: "sub_1", items: { data: [{ id: "si_1" }] } });
		// R2 and its keys, as storage.ts asks for them
		if (url.endsWith("/graphql")) {
			const bucket = JSON.parse(String(init?.body)).variables.bucket;
			if (held.has(bucket) || reqCounts.has(bucket)) {
				const bytes = held.get(bucket) ?? 0;
				const reqs = reqCounts.get(bucket) ?? 0;
				return Response.json({
					data: {
						viewer: {
							accounts: [{ stored: [{ max: { payloadSize: bytes, metadataSize: 0 } }], asked: reqs ? [{ sum: { requests: reqs } }] : [] }],
						},
					},
				});
			}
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
		store: memory(given),
		site,
		stripeKey: "sk_test",
		stripeWebhookSecret: "whsec",
		stripeProduct: "prod_one",
		fetch: net,
		now: () => clock.now,
		usageCache: new Map(),
	};
	return { p, asked, emptied, storedBytes, held, reqCounts, given, clock };
}

// The same, selling storage and giving 1 GB of it free.
function freeTier() {
	const t = tier();
	t.p.buckets = { token: "r2", account: "acct" };
	t.p.addressKey = "address key";
	return t;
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
// what a computer at `from` asks for: storage for the account `k`
const ask = (p: Paid, k: string, from = "203.0.113.7", method = "POST") => call(p, "/api/storage", { method, key: k, headers: { "cf-connecting-ip": from } });
const keyOf = (n: number) => n.toString(16).padStart(64, "0");
const idOf = async (k: string) => (await sha(k)).toString("hex");
const subscribe = (p: Paid) => fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1" });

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
	assert.equal(checkout.get("subscription_data[metadata][plan]"), "100gb");
	// the payment page itself says what ends with the subscription
	assert.match(checkout.get("custom_text[submit][message]") ?? "", /holds more than the free 1 GB, it is deleted/);
	// the connector alone, once sold, is no plan now
	assert.equal((await call(p, `/subscribe/${id}?plan=connector`)).status, 404);
	// first-time subscribers get a 14-day free trial (card upfront) and hosted remote MCP
	assert.equal(checkout.get("subscription_data[trial_period_days]"), "14");
	assert.equal(checkout.get("metadata[trial]"), "1");
	assert.equal(checkout.get("subscription_data[metadata][trial]"), "1");
	assert.equal(checkout.get("allow_promotion_codes"), "true");
	assert.equal(checkout.get("payment_method_collection"), "always");
	// an address that isn't one is that, subscribed or not
	assert.equal((await call(p, "/api/nothing", { key })).status, 404);

	assert.deepEqual(await said(await call(p, "/api/subscription", { key })), { active: false, status: "none", until: 0, plan: "none", storage: 0 });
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

test("connectors for agents are run here no more", async () => {
	const { p, asked } = tier();
	await subscribe(p);
	for (const method of ["PUT", "DELETE"]) assert.equal((await call(p, "/api/connectors/agents", { method, body: method === "PUT" ? "{}" : undefined, key })).status, 404, method);
	assert.ok(!asked.some((a) => a.url.includes("/workers/")));
	assert.equal("connectors" in (await said(await call(p, "/api/subscription", { key }))), false);
});

test("passkeys are kept here no more", async () => {
	const { p } = tier();
	for (const [method, path] of [
		["POST", "/api/passkeys"],
		["DELETE", "/api/passkeys"],
		["POST", "/api/passkeys/challenge"],
		["POST", "/api/passkeys/open"],
	]) {
		assert.equal((await call(p, path, { method, body: method === "POST" ? "{}" : undefined, key })).status, 404, `${method} ${path}`);
	}
	assert.equal("passkeys" in (await said(await call(p, "/api/subscription", { key }))), false);
});

test("a plan with storage gets a bucket of its own and its key, once, until the subscription ends", async () => {
	// without the means to make buckets, no such plan is sold and nothing answers
	const bare = tier().p;
	assert.equal((await call(bare, `/subscribe/${id}?plan=100gb`)).status, 404);
	await fromStripe(bare, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	assert.equal((await call(bare, "/api/storage", { method: "POST", key })).status, 404);

	const { p, asked, emptied, storedBytes, clock } = tier();
	p.buckets = { token: "r2", account: "acct" };
	assert.equal((await call(p, `/subscribe/${id}?plan=2tb`)).status, 404);
	assert.equal((await call(p, `/subscribe/${id}?plan=100gb&interval=week`)).status, 404);
	assert.equal((await call(p, `/subscribe/${id}?plan=100gb`)).status, 303);
	const checkout = asked[0].body as URLSearchParams;
	assert.equal(checkout.get("success_url"), `${site}/subscribed?plan=100gb`);
	assert.equal((await call(p, `/subscribe/${id}?plan=500gb`)).status, 303);
	assert.equal((asked[1].body as URLSearchParams).get("line_items[0][price_data][unit_amount]"), "999");
	// annual billing: $39/yr for 100 GB, $99/yr for 500 GB
	assert.equal((await call(p, `/subscribe/${id}?plan=100gb&interval=year`)).status, 303);
	const yearly100 = asked[2].body as URLSearchParams;
	assert.equal(yearly100.get("line_items[0][price_data][unit_amount]"), "3900");
	assert.equal(yearly100.get("line_items[0][price_data][recurring][interval]"), "year");
	assert.equal(yearly100.get("subscription_data[metadata][interval]"), "year");
	assert.equal((await call(p, `/subscribe/${id}?plan=500gb&interval=year`)).status, 303);
	const yearly500 = asked[3].body as URLSearchParams;
	assert.equal(yearly500.get("line_items[0][price_data][unit_amount]"), "9900");
	assert.equal(yearly500.get("line_items[0][price_data][recurring][interval]"), "year");

	// a subscription from before storage was sold names no plan, and has no storage
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_0" });
	assert.equal((await said(await call(p, "/api/subscription", { key }))).plan, "none");
	assert.equal((await said(await call(p, "/api/subscription", { key }))).storage, 0);
	assert.equal((await call(p, "/api/storage", { method: "POST", key })).status, 402);

	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	const standing = await said(await call(p, "/api/subscription", { key }));
	assert.equal(standing.plan, "100gb");
	assert.equal(standing.storage, 100e9);
	assert.deepEqual(await said(await call(p, "/api/storage", { key })), { bucket: null, endpoint: "https://acct.r2.cloudflarestorage.com", plan: "100gb", quota: 100e9, used: 0, requests: 0, record: null });

	const bucket = `omacloud-${id.slice(0, 32)}`;
	const made = await said(await call(p, "/api/storage", { method: "POST", key }));
	assert.deepEqual(made, {
		bucket,
		endpoint: "https://acct.r2.cloudflarestorage.com",
		region: "auto",
		access_key_id: "key-1",
		secret_access_key: (await sha("token value")).toString("hex"),
		plan: "100gb",
		quota: 100e9,
	});
	// how full it is and what it was asked this month, as Cloudflare counts them for that bucket
	assert.deepEqual(await said(await call(p, "/api/storage", { key })), { bucket, endpoint: "https://acct.r2.cloudflarestorage.com", plan: "100gb", quota: 100e9, used: 42e9, requests: 1000, record: null });
	assert.equal(JSON.parse(asked.find((a) => a.url.endsWith("/graphql"))?.body as string).variables.bucket, bucket);
	// its key reaches that bucket and no other, and the browser page may read it
	const token = JSON.parse(asked.find((a) => a.url.endsWith("/tokens") && a.method === "POST")?.body as string);
	assert.deepEqual(token.policies, [{ effect: "allow", permission_groups: [{ id: "group-rw" }], resources: { [`com.cloudflare.edge.r2.bucket.acct_default_${bucket}`]: "*" } }]);
	const cors = JSON.parse(asked.find((a) => a.url.endsWith(`/r2/buckets/${bucket}/cors`))?.body as string);
	assert.deepEqual(cors.rules[0].allowed.origins, [site]);
	const lifecycle = JSON.parse(asked.find((a) => a.url.endsWith(`/r2/buckets/${bucket}/lifecycle`))?.body as string);
	assert.deepEqual(lifecycle.rules, [
		{
			id: "abort incomplete multipart uploads",
			enabled: true,
			conditions: { prefix: "" },
			abortMultipartUploadsTransition: { condition: { type: "Age", maxAge: 7 * 24 * 3600 } },
		},
	]);
	// the key's id is kept, to take it back by; its secret isn't
	assert.deepEqual(await p.store.storage(id), { subscriber: id, bucket, key: "key-1", previous: null, ended: 0, account: null, sealed: null, overdrawn: 0, record: null, rotated_at: clock.now });

	// the computer leaves this account's key here sealed, under the account in the bucket: what the recovery code gets back in with
	const account = "c".repeat(64);
	const leave = (k: string, body: object) => call(p, "/api/recovery", { method: "PUT", key: k, body: JSON.stringify(body) });
	assert.equal((await call(p, `/api/recovery/${account}`)).status, 404);
	assert.equal((await leave(key, { account, sealed: "not base64 url!" })).status, 400);
	assert.equal((await leave(key, { account, sealed: "c2VhbGVkLWtleQ" })).status, 200);
	assert.deepEqual(await said(await call(p, `/api/recovery/${account}`)), { sealed: "c2VhbGVkLWtleQ" });
	assert.equal((await call(p, `/api/recovery/${"d".repeat(64)}`)).status, 404);

	// a bigger plan, on the same subscription: Stripe is told the new price for its one item
	const change = (plan: string, interval?: string) => call(p, "/api/plan", { method: "POST", key, body: JSON.stringify(interval ? { plan, interval } : { plan }) });
	assert.equal((await change("2tb")).status, 404);
	assert.equal((await change("100gb", "week")).status, 404);
	assert.deepEqual(await said(await change("100gb")), { plan: "100gb", changed: false });
	assert.deepEqual(await said(await change("500gb")), { plan: "500gb", interval: "month", changed: true, cents: 999, storage: 500e9 });
	const told = asked.filter((a) => a.url.endsWith("/v1/subscriptions/sub_1") && a.method === "POST").at(-1)?.body as URLSearchParams;
	assert.equal(told.get("items[0][id]"), "si_1");
	assert.equal(told.get("items[0][price_data][unit_amount]"), "999");
	assert.equal(told.get("items[0][price_data][recurring][interval]"), "month");
	assert.equal(told.get("metadata[plan]"), "500gb");
	// switching to yearly billing on the same plan
	assert.deepEqual(await said(await change("500gb", "year")), { plan: "500gb", interval: "year", changed: true, cents: 9900, storage: 500e9 });
	const toldYearly = asked.filter((a) => a.url.endsWith("/v1/subscriptions/sub_1") && a.method === "POST").at(-1)?.body as URLSearchParams;
	assert.equal(toldYearly.get("items[0][price_data][unit_amount]"), "9900");
	assert.equal(toldYearly.get("items[0][price_data][recurring][interval]"), "year");
	assert.equal(toldYearly.get("metadata[interval]"), "year");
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
	// nor to the connector alone, which is no plan now
	assert.equal((await change("connector")).status, 404);
	assert.equal((await call(p, "/api/plan", { method: "POST", key: "b".repeat(64), body: JSON.stringify({ plan: "100gb" }) })).status, 402);

	// asked again (set up anew from the recovery code): a new key. The one before still works, for the computers that hold it; the one before that goes
	clock.now += ROTATION_COOLDOWN;
	assert.equal((await said(await call(p, "/api/storage", { method: "POST", key }))).access_key_id, "key-2");
	assert.ok(!asked.some((a) => a.url.endsWith("/tokens/key-1") && a.method === "DELETE"));
	clock.now += ROTATION_COOLDOWN;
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

test("d1Store issues zero runtime DDL, and migrations/0001_init.sql is idempotent with free_given_at index", async () => {
	let batches = 0;
	const queries: string[] = [];
	const ddl: string[] = [];
	const db = {
		batch: async (stmts: { sql: string }[]) => {
			batches++;
			ddl.push(...stmts.map((s) => s.sql));
			return stmts.map(() => ({ success: true }));
		},
		prepare: (sql: string) => ({
			sql,
			bind: (..._args: unknown[]) => ({
				first: async () => {
					queries.push(sql);
					return null;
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
			run: async () => {
				ddl.push(sql);
				return { success: true };
			},
		}),
	} as unknown as D1Database;

	assert.equal(await d1Store(db).subscriber("sub-1"), null);
	assert.equal(await d1Store(db).subscriber("sub-1"), null);
	assert.equal(batches, 0);
	assert.equal(ddl.length, 0);
	assert.ok(queries.some((q) => q.includes("FROM subscribers")));
	assert.equal(await d1Store(db).freeGiven("hash", 0), 0);
	assert.ok(queries.some((q) => q.includes("FROM free_given")));
	// Verify atomic reservation + CAS SQL statements
	await d1Store(db).reserveFree!("hash", 100, 10, 3, 50);
	assert.ok(queries.some((q) => q.includes("INSERT INTO free_given") && q.includes("RETURNING rowid")));
	await d1Store(db).releaseFree!("42");
	assert.ok(queries.some((q) => q.includes("DELETE FROM free_given WHERE rowid = ?")));
	await d1Store(db).createStorage!({ subscriber: "s", bucket: "b", key: "k1", ended: 0 });
	assert.ok(queries.some((q) => q.includes("INSERT OR IGNORE INTO storage")));
	await d1Store(db).rotateStorage!("s", { key: "k1", ended: 0, overdrawn: 0 }, { subscriber: "s", bucket: "b", key: "k2", previous: "k1", ended: 0, rotated_at: 100 });
	assert.ok(queries.some((q) => q.includes("UPDATE storage SET key = ?") && q.includes("WHERE subscriber = ? AND key = ? AND ended = ? AND overdrawn = ?")));

	// Verify migrations/0001_init.sql applies cleanly twice (idempotent on existing prod DBs),
	// defines all expected tables/indexes without passkeys, and indexes free_given(at).
	const migrationSql = readFileSync(new URL("../migrations/0001_init.sql", import.meta.url).pathname, "utf8");
	const sqlite = new DatabaseSync(":memory:");
	try {
		sqlite.exec(migrationSql);
		sqlite.exec(migrationSql);
		const tables = new Set(
			(sqlite.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all() as { name: string }[]).map((r) => r.name),
		);
		for (const t of ["subscribers", "storage", "free_given", "mcp_clients", "mcp_codes", "mcp_tokens", "mcp_pairings", "mcp_preview_usage"]) {
			assert.ok(tables.has(t), `missing table ${t}`);
		}
		assert.ok(!tables.has("passkeys"));
		const plan = (sql: string, ...args: (string | number)[]) =>
			(sqlite.prepare(`EXPLAIN QUERY PLAN ${sql}`).all(...args) as { detail: string }[]).map((r) => r.detail).join("\n");
		assert.match(plan("SELECT COUNT(*) FROM free_given WHERE at > ?", 100), /free_given_at/);
		assert.match(plan("DELETE FROM free_given WHERE at <= ?", 100), /free_given_at/);
	} finally {
		sqlite.close();
	}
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

test("storage is free up to 1 GB, with no subscription and nothing asked of Stripe", async () => {
	// with no key to count networks by, nothing is free
	const off = tier();
	off.p.buckets = { token: "r2", account: "acct" };
	assert.equal((await ask(off.p, key)).status, 402);

	const { p, asked, held } = freeTier();
	const bucket = `omacloud-${id.slice(0, 32)}`;
	assert.deepEqual(await said(await ask(p, key, undefined, "GET")), { bucket: null, endpoint: "https://acct.r2.cloudflarestorage.com", plan: "free", quota: 1e9, used: 0, requests: 0, record: null });
	const made = await said(await ask(p, key));
	assert.equal(made.bucket, bucket);
	assert.equal(made.access_key_id, "key-1");
	assert.equal(made.plan, "free");
	assert.equal(made.quota, 1e9);
	held.set(bucket, 0.4e9);
	const standing = await said(await ask(p, key, undefined, "GET"));
	assert.equal(standing.plan, "free");
	assert.equal(standing.quota, 1e9);
	assert.equal(standing.used, 0.4e9);
	// what the recovery code needs is kept for free storage too
	const account = "c".repeat(64);
	assert.equal((await call(p, "/api/recovery", { method: "PUT", key, body: JSON.stringify({ account, sealed: "c2VhbGVk" }) })).status, 200);
	assert.deepEqual(await said(await call(p, `/api/recovery/${account}`)), { sealed: "c2VhbGVk" });
	assert.ok(!asked.some((a) => a.url.startsWith("https://api.stripe.com/")));
	// and the subscription it isn't is said as before
	assert.equal((await said(await call(p, "/api/subscription", { key }))).active, false);
});

test("a network gets 3 new free accounts a day, and the site keeps only a keyed hash of its address", async () => {
	const { p, given, clock } = freeTier();
	for (let n = 1; n <= 3; n++) assert.equal((await ask(p, keyOf(n))).status, 200, `account ${n}`);
	const fourth = await ask(p, keyOf(4));
	assert.equal(fourth.status, 429);
	const refused = (await said(fourth)).error;
	assert.equal(refused.code, "too_many");
	assert.match(refused.message, /try again tomorrow/);
	assert.match(refused.message, /omacloud subscription plan 100gb/);
	// an account that has storage already asks again (set up anew from the recovery code) uncounted
	clock.now += ROTATION_COOLDOWN;
	assert.equal((await ask(p, keyOf(1))).status, 200);
	// another network is another count; an IPv6 network is its /64
	assert.equal((await ask(p, keyOf(5), "198.51.100.1")).status, 200);
	for (const [n, from] of [
		[6, "2001:db8:1:2::1"],
		[7, "2001:db8:1:2:aaaa::9"],
		[8, "2001:0db8:0001:0002:ffff:ffff:ffff:ffff"],
	] as const) {
		assert.equal((await ask(p, keyOf(n), from)).status, 200, from);
	}
	assert.equal((await ask(p, keyOf(9), "2001:db8:1:2:1:2:3:4")).status, 429);
	assert.equal((await ask(p, keyOf(9), "2001:db8:1:3::1")).status, 200);
	// never the address itself: its HMAC under the Worker's secret
	const hashed = createHmac("sha256", "address key").update("203.0.113.7").digest("hex");
	assert.equal(given.filter((g) => g.address === hashed).length, 3);
	assert.ok(given.every((g) => /^[0-9a-f]{64}$/.test(g.address)));
	// a day on, the daily check forgets them, and the network may set up more
	clock.now += 24 * 3600;
	await daily(p, () => {});
	assert.equal(given.length, 0);
	assert.equal((await ask(p, keyOf(4))).status, 200);
});

test("global daily free-bucket cap stops distributed abuse across distinct networks", async () => {
	const { p, given, clock } = freeTier();
	for (let n = 1; n <= 50; n++) {
		given.push({ address: `net-${n}`, at: clock.now - 60 });
	}
	const blocked = await ask(p, keyOf(99), "198.51.100.99");
	assert.equal(blocked.status, 429);
	assert.equal((await said(blocked)).error.code, "free_paused");
	// resets once old entries expire after 24h
	clock.now += 24 * 3600;
	await daily(p, () => {});
	assert.equal((await ask(p, keyOf(99), "198.51.100.99")).status, 200);
});

test("daily check revokes keys for buckets hammering excessive R2 requests", async () => {
	const { p, asked, reqCounts, clock } = freeTier();
	const bucketOf = (i: string) => `omacloud-${i.slice(0, 32)}`;
	const noisy = keyOf(10);
	const noisyId = await idOf(noisy);
	await ask(p, noisy);
	reqCounts.set(bucketOf(noisyId), 300_000);
	const lines: string[] = [];
	const before = asked.length;
	await daily(p, (l) => lines.push(l));
	assert.ok(asked.slice(before).some((a) => a.url.endsWith("/tokens/key-1") && a.method === "DELETE"));
	assert.equal((await p.store.storage(noisyId))?.overdrawn, clock.now);
	assert.ok(lines.some((l) => l.includes("300000 requests")));
	const refused = await ask(p, noisy);
	assert.equal(refused.status, 429);
	assert.equal((await said(refused)).error.code, "too_many_requests");
});

test("an IPv6 address counts as its /64", () => {
	assert.equal(network("203.0.113.7"), "203.0.113.7");
	assert.equal(network("2001:db8:1:2::1"), "2001:db8:1:2::/64");
	assert.equal(network("2001:0db8:0001:0002:ffff:ffff:ffff:ffff"), "2001:db8:1:2::/64");
	assert.equal(network("::1"), "0:0:0:0::/64");
	assert.equal(network("fe80::"), "fe80:0:0:0::/64");
});

test("the daily check takes back the keys of storage well over its plan's quota, free or paid", async () => {
	const { p, asked, held, clock } = freeTier();
	const bucketOf = (i: string) => `omacloud-${i.slice(0, 32)}`;
	// over three times the quota: a client that ignored it; asked twice, so it has a key before the last too.
	// Honest computers within 3x of their plan's space stay
	const [greedy, near, payer, abusivePayer] = [keyOf(1), keyOf(2), keyOf(3), keyOf(4)];
	const [greedyId, nearId, payerId, abusivePayerId] = await Promise.all([greedy, near, payer, abusivePayer].map(idOf));
	await ask(p, greedy);
	clock.now += ROTATION_COOLDOWN;
	await ask(p, greedy);
	const greedyRotatedAt = clock.now;
	await ask(p, near);
	await fromStripe(p, "checkout.session.completed", { client_reference_id: payerId, customer: "cus_3", subscription: "sub_3", metadata: { plan: "100gb" } });
	await ask(p, payer);
	await fromStripe(p, "checkout.session.completed", { client_reference_id: abusivePayerId, customer: "cus_4", subscription: "sub_4", metadata: { plan: "100gb" } });
	await ask(p, abusivePayer);
	held.set(bucketOf(greedyId), 3.2e9);
	held.set(bucketOf(nearId), 2e9);
	held.set(bucketOf(payerId), 150e9);
	held.set(bucketOf(abusivePayerId), 350e9);
	const lines: string[] = [];
	const before = asked.length;
	await daily(p, (line) => lines.push(line));
	const since = asked.slice(before);
	for (const k of ["key-1", "key-2", "key-5"]) assert.ok(since.some((a) => a.url.endsWith(`/tokens/${k}`) && a.method === "DELETE"), k);
	assert.equal(since.filter((a) => a.url.includes("/tokens/") && a.method === "DELETE").length, 3);
	assert.deepEqual(await p.store.storage(greedyId), { subscriber: greedyId, bucket: bucketOf(greedyId), key: "key-2", previous: null, ended: 0, account: null, sealed: null, overdrawn: clock.now, record: null, rotated_at: greedyRotatedAt });
	assert.equal((await p.store.storage(nearId))?.overdrawn, 0);
	assert.equal((await p.store.storage(payerId))?.overdrawn, 0);
	assert.equal((await p.store.storage(abusivePayerId))?.overdrawn, clock.now);
	const measured = since.filter((a) => a.url.endsWith("/graphql")).map((a) => JSON.parse(String(a.body)).variables.bucket);
	assert.deepEqual(measured.sort(), [bucketOf(greedyId), bucketOf(nearId), bucketOf(payerId), bucketOf(abusivePayerId)].sort());
	assert.ok(lines.some((l) => l.includes(bucketOf(greedyId)) && l.includes("3.2 GB")), lines.join("\n"));
	assert.ok(lines.some((l) => l.includes(bucketOf(abusivePayerId)) && l.includes("350 GB")), lines.join("\n"));
	assert.ok(lines.some((l) => /4 buckets measured, the keys of 2 taken back/.test(l)), lines.join("\n"));
	// no new key while it stays over
	const refused = await ask(p, greedy);
	assert.equal(refused.status, 402);
	const why = (await said(refused)).error;
	assert.equal(why.code, "over_quota");
	assert.match(why.message, /omacloud subscription plan 100gb/);
	const paidRefused = await ask(p, abusivePayer);
	assert.equal(paidRefused.status, 402);
	assert.equal((await said(paidRefused)).error.code, "over_quota");
	// once it doesn't come in again, the next day's check measures it no more
	const later = asked.length;
	await daily(p, () => {});
	assert.ok(!asked.slice(later).some((a) => a.url.endsWith("/graphql") && String(a.body).includes(bucketOf(greedyId))));
	assert.ok(!asked.slice(later).some((a) => a.url.endsWith("/graphql") && String(a.body).includes(bucketOf(abusivePayerId))));
	// subscribed, it fits its plan: a key again, and the mark goes
	await fromStripe(p, "checkout.session.completed", { client_reference_id: greedyId, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	const back = await said(await ask(p, greedy));
	assert.equal(back.plan, "100gb");
	assert.equal(back.quota, 100e9);
	assert.equal((await p.store.storage(greedyId))?.overdrawn, 0);
	assert.equal((await p.store.storage(greedyId))?.previous, null);
});

test("the key a computer left is kept for the key in use alone, and handed to the account's computers", async () => {
	const { p, held, clock } = freeTier();
	const leave = (access_key_id: unknown, record: unknown, k = key) => call(p, "/api/storage/key", { method: "PUT", key: k, body: JSON.stringify({ access_key_id, record }) });
	const left = async () => (await said(await ask(p, key, undefined, "GET"))).record;
	// nothing to leave it for before there's storage
	assert.equal((await leave("key-1", "sealed one")).status, 409);
	await ask(p, key);
	assert.equal((await leave("key-1", "")).status, 400);
	assert.equal((await leave("key-1", "x".repeat(65537))).status, 400);
	assert.equal((await leave(1, "sealed one")).status, 400);
	assert.equal((await leave("key-1", "sealed one", keyOf(9))).status, 409);
	assert.equal((await leave("key-1", "sealed one")).status, 200);
	assert.equal(await left(), "sealed one");
	// a new key clears it, and the one before is no longer the key in use
	clock.now += ROTATION_COOLDOWN;
	await ask(p, key);
	assert.equal(await left(), null);
	assert.equal((await leave("key-1", "sealed one")).status, 409);
	assert.equal((await leave("key-2", "sealed two")).status, 200);
	assert.equal(await left(), "sealed two");
	// taken back with the keys: none is handed out, and nothing is left until a new key
	held.set(`omacloud-${id.slice(0, 32)}`, 3.5e9);
	await daily(p, () => {});
	assert.equal(await left(), null);
	assert.equal((await leave("key-2", "sealed two")).status, 409);
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	const back = await said(await ask(p, key));
	assert.equal(back.access_key_id, "key-3");
	assert.equal((await leave("key-3", "sealed three")).status, 200);
	assert.equal(await left(), "sealed three");
});

test("a paid plan that ends holding 1 GB or less becomes free storage, which no sweep deletes", async () => {
	const { p, asked, emptied, held, clock } = freeTier();
	const bucket = `omacloud-${id.slice(0, 32)}`;
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	await ask(p, key);
	clock.now += ROTATION_COOLDOWN;
	await ask(p, key);
	held.set(bucket, 0.9e9);
	const before = asked.length;
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	// its keys stay, and nothing is emptied
	assert.ok(!asked.slice(before).some((a) => (a.url.includes("/tokens/") && a.method === "DELETE") || a.url.endsWith("/lifecycle")));
	assert.equal((await p.store.storage(id))?.ended, 0);
	const standing = await said(await ask(p, key, undefined, "GET"));
	assert.equal(standing.plan, "free");
	assert.equal(standing.quota, 1e9);
	// what Stripe says later sweeps the ended buckets, never this one
	emptied.value = true;
	await fromStripe(p, "customer.subscription.updated", { id: "sub_none", status: "active" });
	await daily(p, () => {});
	assert.ok(!asked.some((a) => a.url.endsWith(`/r2/buckets/${bucket}`) && a.method === "DELETE"));
	assert.equal((await p.store.storage(id))?.bucket, bucket);
	// and it's asked again as free storage, with no count against the network
	clock.now += ROTATION_COOLDOWN;
	assert.equal((await said(await ask(p, key))).plan, "free");
});

test("a paid plan that ends holding more than 1 GB is deleted, and its account waits for that to set up free", async () => {
	const { p, asked, emptied, held } = freeTier();
	const bucket = `omacloud-${id.slice(0, 32)}`;
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	await ask(p, key);
	held.set(bucket, 1.5e9);
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	assert.ok(asked.some((a) => a.url.endsWith("/tokens/key-1") && a.method === "DELETE"));
	assert.ok(asked.some((a) => a.url.endsWith(`/r2/buckets/${bucket}/lifecycle`) && JSON.parse(String(a.body)).rules[0]?.deleteObjectsTransition?.condition?.type === "Age"));
	assert.ok((await p.store.storage(id))?.ended);
	// not free storage while it's being emptied: that would stop the emptying
	const early = await ask(p, key);
	assert.equal(early.status, 409);
	assert.match((await said(early)).error.message, /try again tomorrow/);
	// the daily check deletes it once it's empty, and then it can start free
	emptied.value = true;
	await daily(p, () => {});
	assert.ok(asked.some((a) => a.url.endsWith(`/r2/buckets/${bucket}`) && a.method === "DELETE"));
	assert.equal(await p.store.storage(id), null);
	assert.equal((await said(await ask(p, key))).plan, "free");
});

test("GET /api/storage skips GraphQL with ?usage=0, caches analytics for 5 minutes, and caches READ_WRITE perm group", async () => {
	const { p, asked, held, clock } = freeTier();
	// Distinct account ID so perm-group cache assertion is independent of earlier tests
	p.buckets = { token: "r2", account: "acct-cache-test" };
	const bucket = `omacloud-${id.slice(0, 32)}`;
	await ask(p, key);
	clock.now += ROTATION_COOLDOWN;
	await ask(p, key);
	const permCalls = asked.filter((a) => a.url.includes("/tokens/permission_groups"));
	assert.equal(permCalls.length, 1, "READ_WRITE permission group ID should be cached per account");

	await call(p, "/api/storage/key", { method: "PUT", key, body: JSON.stringify({ access_key_id: "key-2", record: "sealed-rec" }) });
	held.set(bucket, 0.25e9);

	// `?usage=0` returns bucket/endpoint/record without hitting R2 GraphQL analytics
	const beforeSkip = asked.length;
	const skipped = await said(await call(p, "/api/storage?usage=0", { key }));
	assert.equal(skipped.bucket, bucket);
	assert.equal(skipped.record, "sealed-rec");
	assert.equal(skipped.used, 0);
	assert.equal(asked.slice(beforeSkip).filter((a) => a.url.endsWith("/graphql")).length, 0);

	// Standard GET /api/storage queries GraphQL once and serves cached value within 5 minutes
	const beforeFirst = asked.length;
	assert.equal((await said(await ask(p, key, undefined, "GET"))).used, 0.25e9);
	assert.equal(asked.slice(beforeFirst).filter((a) => a.url.endsWith("/graphql")).length, 1);

	held.set(bucket, 0.75e9);
	clock.now += 120;
	const beforeCached = asked.length;
	assert.equal((await said(await ask(p, key, undefined, "GET"))).used, 0.25e9);
	assert.equal(asked.slice(beforeCached).filter((a) => a.url.endsWith("/graphql")).length, 0);

	// Past the 5-minute TTL, GraphQL is queried again
	clock.now += 200;
	const beforeRefresh = asked.length;
	assert.equal((await said(await ask(p, key, undefined, "GET"))).used, 0.75e9);
	assert.equal(asked.slice(beforeRefresh).filter((a) => a.url.endsWith("/graphql")).length, 1);
});

test("Stripe webhook offloads sweep() to waitUntil when provided", async () => {
	const { p, emptied, held } = freeTier();
	const bucket = `omacloud-${id.slice(0, 32)}`;
	await fromStripe(p, "checkout.session.completed", { client_reference_id: id, customer: "cus_1", subscription: "sub_1", metadata: { plan: "100gb" } });
	await ask(p, key);
	held.set(bucket, 1.5e9);
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_1", status: "canceled" });
	assert.ok((await p.store.storage(id))?.ended);

	// Pause bucket deletion so we can verify webhook returns before sweep completes
	emptied.value = true;
	let releaseDelete!: () => void;
	const origFetch = p.fetch;
	p.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
		if (/\/r2\/buckets\/[^/]+$/.test(String(input)) && init?.method === "DELETE") {
			await new Promise<void>((r) => (releaseDelete = r));
		}
		return origFetch(input, init);
	}) as typeof fetch;

	const background: Promise<unknown>[] = [];
	p.waitUntil = (promise) => void background.push(promise);

	const res = await fromStripe(p, "customer.subscription.updated", { id: "sub_none", status: "active" });
	assert.equal(res.status, 200);
	assert.equal(background.length, 1);
	// Sweep is still in flight; ended row is still present until waitUntil finishes
	assert.ok((await p.store.storage(id))?.ended);
	releaseDelete();
	await Promise.all(background);
	assert.equal(await p.store.storage(id), null);
});

test("first subscription gets a 14-day free trial; returning canceled accounts bill without a second trial", async () => {
	const { p, asked } = freeTier();
	const first = await call(p, `/subscribe/${id}?plan=100gb`);
	assert.equal(first.status, 303);
	const firstBody = asked[0].body as URLSearchParams;
	assert.equal(firstBody.get("subscription_data[trial_period_days]"), "14");
	assert.equal(firstBody.get("payment_method_collection"), "always");
	assert.match(firstBody.get("custom_text[submit][message]") ?? "", /14 days free/);

	// Checkout with trial metadata lands as trialing (active) immediately
	await fromStripe(p, "checkout.session.completed", {
		client_reference_id: id,
		customer: "cus_1",
		subscription: "sub_trial",
		metadata: { plan: "100gb", trial: "1" },
	});
	const during = await said(await call(p, "/api/subscription", { key }));
	assert.equal(during.active, true);
	assert.equal(during.status, "trialing");
	assert.equal(during.plan, "100gb");
	assert.equal(during.storage, 100e9);

	// Canceling ends the trial; re-subscribing gets no second 14-day trial
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_trial", status: "canceled" });
	const again = await call(p, `/subscribe/${id}?plan=100gb`);
	assert.equal(again.status, 303);
	const againBody = asked.at(-1)!.body as URLSearchParams;
	assert.equal(againBody.get("subscription_data[trial_period_days]"), null);
	assert.equal(againBody.get("payment_method_collection"), "if_required");
});

test("HIGH-9: concurrent POST /api/storage enforces free daily caps atomically and releases slots on failure", async () => {
	const { p, given, clock } = freeTier();
	const origFetch = p.fetch;
	let failNextMakeBucket = false;
	p.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		if (url.endsWith("/r2/buckets") && init?.method === "POST") {
			await new Promise((r) => setTimeout(r, 10));
			if (failNextMakeBucket) {
				failNextMakeBucket = false;
				return Response.json({ success: false, errors: [{ message: "cf down" }] }, { status: 500 });
			}
		}
		return origFetch(input, init);
	}) as typeof fetch;

	// 1. Failure during Cloudflare API releases the reserved free_given slot immediately.
	failNextMakeBucket = true;
	await assert.rejects(ask(p, keyOf(1), "198.51.100.10"), /cf down/);
	assert.equal(given.length, 0, "failed provisioning must release reserved free_given slot");

	// 2. Burst of 6 concurrent requests from the same IP allows at most 3 (no TOCTOU bypass).
	const burst = await Promise.all([1, 2, 3, 4, 5, 6].map((n) => ask(p, keyOf(n), "198.51.100.10")));
	const ok = burst.filter((r) => r.status === 200);
	const limited = burst.filter((r) => r.status === 429);
	assert.equal(ok.length, 3);
	assert.equal(limited.length, 3);
	assert.equal(given.length, 3);
	for (const r of limited) assert.equal((await said(r)).error.code, "too_many");

	// 3. Burst across distinct IPs near global 50/day cap cannot exceed 50.
	for (let i = 0; i < 45; i++) given.push({ address: `other-${i}`, at: clock.now - 10 });
	assert.equal(given.length, 48);
	const globalBurst = await Promise.all([10, 11, 12, 13, 14].map((n) => ask(p, keyOf(n), `203.0.113.${n}`)));
	assert.equal(globalBurst.filter((r) => r.status === 200).length, 2);
	const globalLimited = globalBurst.filter((r) => r.status === 429);
	assert.equal(globalLimited.length, 3);
	for (const r of globalLimited) assert.equal((await said(r)).error.code, "free_paused");
	assert.equal(given.length, 50);
});

test("HIGH-9: concurrent POST /api/storage setup & rotation use CAS, drop losing R2 tokens immediately, and enforce cooldown", async () => {
	const { p, asked, given, clock } = freeTier();
	const origFetch = p.fetch;

	// Hold makeKey until both concurrent requests have minted a token to maximize race overlap.
	let releaseKeys: (() => void) | null = null;
	let holdKeys: Promise<void> | null = null;
	let makeKeyHits = 0;
	p.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		const res = await origFetch(input, init);
		if (holdKeys && url.endsWith("/tokens") && init?.method === "POST") {
			makeKeyHits++;
			await holdKeys;
		}
		return res;
	}) as typeof fetch;

	// 1. Concurrent initial setup on the same brand-new account: one wins (200), loser drops its token (409) & releases free slot.
	holdKeys = new Promise<void>((r) => (releaseKeys = r));
	makeKeyHits = 0;
	const initA = ask(p, keyOf(50), "198.51.100.50");
	const initB = ask(p, keyOf(50), "198.51.100.50");
	while (makeKeyHits < 2) await new Promise((r) => setTimeout(r, 1));
	releaseKeys!();
	holdKeys = null;
	const [rInitA, rInitB] = await Promise.all([initA, initB]);
	assert.deepEqual([rInitA.status, rInitB.status].sort(), [200, 409]);
	assert.equal(given.length, 1, "losing initial setup must release its reserved free_given slot");
	const winnerInitKey = (await said(rInitA.status === 200 ? rInitA : rInitB)).access_key_id as string;
	const loserInitKey = winnerInitKey === "key-1" ? "key-2" : "key-1";
	assert.ok(asked.some((a) => a.url.endsWith(`/tokens/${loserInitKey}`) && a.method === "DELETE"), "losing initial R2 token must be revoked immediately");

	// 2. Immediate rotation within ROTATION_COOLDOWN is refused with 429 too_soon without calling Cloudflare.
	const beforeCooldown = asked.length;
	const tooSoon = await ask(p, keyOf(50), "198.51.100.50");
	assert.equal(tooSoon.status, 429);
	assert.equal((await said(tooSoon)).error.code, "too_soon");
	assert.equal(asked.slice(beforeCooldown).filter((a) => a.url.endsWith("/tokens")).length, 0);

	// 3. Past cooldown, two concurrent rotations race: one wins (200), loser gets 409 and immediately drops its newly minted R2 token.
	clock.now += ROTATION_COOLDOWN;
	const beforeRotate = asked.length;
	holdKeys = new Promise<void>((r) => (releaseKeys = r));
	makeKeyHits = 0;
	const rotA = ask(p, keyOf(50), "198.51.100.50");
	const rotB = ask(p, keyOf(50), "198.51.100.50");
	while (makeKeyHits < 2) await new Promise((r) => setTimeout(r, 1));
	releaseKeys!();
	holdKeys = null;
	const [rRotA, rRotB] = await Promise.all([rotA, rotB]);
	assert.deepEqual([rRotA.status, rRotB.status].sort(), [200, 409]);
	const winnerRotKey = (await said(rRotA.status === 200 ? rRotA : rRotB)).access_key_id as string;
	const loserRotKey = winnerRotKey === "key-3" ? "key-4" : "key-3";
	assert.ok(
		asked.slice(beforeRotate).some((a) => a.url.endsWith(`/tokens/${loserRotKey}`) && a.method === "DELETE"),
		"losing rotation R2 token must be revoked immediately",
	);
	assert.equal((await p.store.storage(await idOf(keyOf(50))))?.key, winnerRotKey);

	// 4. daily() invokes pruneMcp hook when configured.
	let prunedAt = 0;
	p.pruneMcp = async (ts) => {
		prunedAt = ts;
	};
	await daily(p, () => {});
	assert.equal(prunedAt, clock.now);
});

test("MED-8: retried and out-of-order Stripe webhooks do not resurrect canceled subs, revert upgrades, or drop early subscription.updated", async () => {
	const { p } = freeTier();

	// 1. Out-of-order customer.subscription.updated arriving BEFORE checkout.session.completed upserts the subscriber.
	await fromStripe(p, "customer.subscription.updated", {
		id: "sub_early",
		customer: "cus_early",
		status: "trialing",
		trial_end: 1_801_209_600,
		metadata: { subscriber: id, plan: "100gb" },
	});
	assert.deepEqual(await said(await call(p, "/api/subscription", { key })), {
		active: true,
		status: "trialing",
		until: 1_801_209_600,
		plan: "100gb",
		storage: 100e9,
	});
	assert.equal((await p.store.subscriber(id))?.customer, "cus_early");

	// Delayed checkout.session.completed for the same subscription does NOT clobber until/status/plan.
	await fromStripe(p, "checkout.session.completed", {
		client_reference_id: id,
		customer: "cus_early",
		subscription: "sub_early",
		metadata: { plan: "100gb", trial: "1" },
	});
	assert.deepEqual(await said(await call(p, "/api/subscription", { key })), {
		active: true,
		status: "trialing",
		until: 1_801_209_600,
		plan: "100gb",
		storage: 100e9,
	});

	// 2. Active subscription upgraded from 100gb -> 500gb; retried checkout.session.completed does NOT revert plan, status, or until.
	await fromStripe(p, "customer.subscription.updated", {
		id: "sub_early",
		customer: "cus_early",
		status: "active",
		current_period_end: 1_803_000_000,
		metadata: { subscriber: id, plan: "100gb" },
	});
	await call(p, "/api/plan", { method: "POST", key, body: JSON.stringify({ plan: "500gb" }) });
	assert.equal((await said(await call(p, "/api/subscription", { key }))).plan, "500gb");

	await fromStripe(p, "checkout.session.completed", {
		client_reference_id: id,
		customer: "cus_early",
		subscription: "sub_early",
		metadata: { plan: "100gb", trial: "1" },
	});
	assert.deepEqual(await said(await call(p, "/api/subscription", { key })), {
		active: true,
		status: "active",
		until: 1_803_000_000,
		plan: "500gb",
		storage: 500e9,
	});

	// 3. Canceled subscription; retried checkout.session.completed for the same subscription does NOT resurrect it.
	await fromStripe(p, "customer.subscription.deleted", { id: "sub_early", status: "canceled" });
	assert.equal((await said(await call(p, "/api/subscription", { key }))).active, false);

	await fromStripe(p, "checkout.session.completed", {
		client_reference_id: id,
		customer: "cus_early",
		subscription: "sub_early",
		metadata: { plan: "100gb" },
	});
	assert.equal((await said(await call(p, "/api/subscription", { key }))).active, false);
	assert.equal((await said(await call(p, "/api/subscription", { key }))).status, "canceled");

	// 4. Returning canceled subscriber whose new checkout's subscription.updated arrives first gets new customer + sub ID.
	await fromStripe(p, "customer.subscription.updated", {
		id: "sub_return",
		customer: "cus_return",
		status: "active",
		current_period_end: 1_805_000_000,
		metadata: { subscriber: id, plan: "500gb" },
	});
	assert.deepEqual(await p.store.subscriber(id), {
		id,
		customer: "cus_return",
		subscription: "sub_return",
		status: "active",
		until: 1_805_000_000,
		plan: "500gb",
	});

	// 5. subscription.updated with invalid subscriber ID or missing customer does NOT insert a row;
	//    subscription.deleted for an unknown subscriber does NOT insert a phantom row.
	const otherId = "f".repeat(64);
	await fromStripe(p, "customer.subscription.updated", {
		id: "sub_no_cust",
		status: "active",
		metadata: { subscriber: otherId, plan: "100gb" },
	});
	assert.equal(await p.store.subscriber(otherId), null);

	await fromStripe(p, "customer.subscription.updated", {
		id: "sub_bad_meta",
		customer: "cus_bad",
		status: "active",
		metadata: { subscriber: "not-64-hex", plan: "100gb" },
	});
	assert.equal(await p.store.bySubscription("sub_bad_meta"), null);

	await fromStripe(p, "customer.subscription.deleted", {
		id: "sub_unknown_del",
		customer: "cus_del",
		status: "canceled",
		metadata: { subscriber: otherId, plan: "100gb" },
	});
	assert.equal(await p.store.subscriber(otherId), null);
});
