// Storage for a subscriber who has none of their own: a bucket in Omacloud's
// Cloudflare account, R2, and a key that reaches that bucket alone. The site
// makes both and hands the key to the subscriber's computer once; from then
// on it's a bucket like anyone's, read and written by their computers
// directly, holding what only they can decrypt. This site is never in the
// way of a file, and keeps the key's id, not its secret.

export interface Buckets {
	// a token that may make buckets and the tokens that are their keys
	token: string;
	account: string;
}

interface BucketKey {
	id: string;
	secret: string;
}

const API = "https://api.cloudflare.com/client/v4";
// what R2 calls a key that reads and writes the objects of the buckets it names
const READ_WRITE = "Workers R2 Storage Bucket Item Write";
const ABORT_MULTIPART_SECONDS = 7 * 24 * 3600;

const hex = (bytes: ArrayBuffer) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");

async function call(b: Buckets, net: typeof fetch, what: string, path: string, method: string, body?: unknown): Promise<{ status: number; ok: boolean; result: any; words: string }> {
	const response = await net(`${API}/accounts/${b.account}/${path}`, {
		method,
		headers: { authorization: `Bearer ${b.token}`, ...(body === undefined ? {} : { "content-type": "application/json" }) },
		body: body === undefined ? undefined : JSON.stringify(body),
	});
	const said = (await response.json().catch(() => null)) as { success?: boolean; result?: unknown; errors?: { message: string }[] } | null;
	const ok = response.ok && said?.success !== false;
	const words = `Cloudflare refused ${what}: ${said?.errors?.map((e) => e.message).join("; ") || `it answered ${response.status}`}`;
	return { status: response.status, ok, result: said?.result, words };
}

async function must(b: Buckets, net: typeof fetch, what: string, path: string, method: string, body?: unknown): Promise<any> {
	const answer = await call(b, net, what, path, method, body);
	if (!answer.ok) throw Object.assign(new Error(answer.words), { status: answer.status });
	return answer.result;
}

/** Where a computer reaches the buckets: R2's S3 address for the account. */
export const endpoint = (b: Buckets) => `https://${b.account}.r2.cloudflarestorage.com`;

/** Make the bucket `name`, readable and writable from the browser page at `origin`. One that's there already is kept, and no longer emptied if it was being. */
export async function makeBucket(b: Buckets, net: typeof fetch, name: string, origin: string): Promise<void> {
	const made = await call(b, net, "making the bucket", "r2/buckets", "POST", { name });
	if (!made.ok && made.status !== 409) throw Object.assign(new Error(made.words), { status: made.status });
	// Omacloud in a browser reads the bucket from this site's page; also replace
	// any deletion rule left from an ended subscription with a 7-day abort rule
	// for incomplete multipart uploads.
	await Promise.all([
		must(b, net, "letting the browser page read the bucket", `r2/buckets/${name}/cors`, "PUT", {
			rules: [{ allowed: { origins: [origin], methods: ["GET", "HEAD", "PUT"], headers: ["*"] }, exposeHeaders: ["ETag"], maxAgeSeconds: 3600 }],
		}),
		must(b, net, "keeping what goes in the bucket", `r2/buckets/${name}/lifecycle`, "PUT", {
			rules: [
				{
					id: "abort incomplete multipart uploads",
					enabled: true,
					conditions: { prefix: "" },
					abortMultipartUploadsTransition: { condition: { type: "Age", maxAge: ABORT_MULTIPART_SECONDS } },
				},
			],
		}),
	]);
}

// Static R2 permission group IDs cached per Worker isolate (plain strings only, never cross-request Promises).
const readWriteGroupIds = new Map<string, string>();

/** A key that reads and writes the bucket `name`, and no other. */
export async function makeKey(b: Buckets, net: typeof fetch, name: string): Promise<BucketKey> {
	let groupId = readWriteGroupIds.get(b.account);
	if (!groupId) {
		const groups = (await must(b, net, "naming the permission", `tokens/permission_groups?name=${encodeURIComponent(READ_WRITE)}`, "GET")) as { id: string; name: string }[];
		const group = groups.find((g) => g.name === READ_WRITE);
		if (!group) throw new Error(`Cloudflare has no permission named ${READ_WRITE}`);
		groupId = group.id;
		readWriteGroupIds.set(b.account, groupId);
	}
	const token = (await must(b, net, "making the bucket's key", "tokens", "POST", {
		name: `omacloud storage ${name}`,
		policies: [{ effect: "allow", permission_groups: [{ id: groupId }], resources: { [`com.cloudflare.edge.r2.bucket.${b.account}_default_${name}`]: "*" } }],
	})) as { id: string; value: string };
	// R2's S3 key for a token: its id, and the SHA-256 of its value
	return { id: token.id, secret: hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token.value))) };
}

/**
 * How much the bucket `name` holds, in bytes, and how many requests it took
 * in the last 30 days, as Cloudflare's analytics have them (which run some
 * minutes behind). A bucket too new to be in them holds nothing yet.
 */
// The storage's newest reading needs its time as a dimension: Cloudflare
// orders by nothing that isn't one ("cannot order by datetime"), which the
// first real run of this found.
export async function usage(b: Buckets, net: typeof fetch, name: string, now: number): Promise<{ bytes: number; requests: number }> {
	const day = 24 * 3600;
	const at = (seconds: number) => new Date(seconds * 1000).toISOString();
	const response = await net(`${API}/graphql`, {
		method: "POST",
		headers: { authorization: `Bearer ${b.token}`, "content-type": "application/json" },
		body: JSON.stringify({
			query: `query ($account: string!, $bucket: string, $recent: Time, $month: Time, $now: Time) {
	viewer {
		accounts(filter: { accountTag: $account }) {
			stored: r2StorageAdaptiveGroups(limit: 1, filter: { datetime_geq: $recent, datetime_leq: $now, bucketName: $bucket }, orderBy: [datetime_DESC]) {
				max { payloadSize metadataSize }
				dimensions { datetime }
			}
			asked: r2OperationsAdaptiveGroups(limit: 10000, filter: { datetime_geq: $month, datetime_leq: $now, bucketName: $bucket }) {
				sum { requests }
			}
		}
	}
}`,
			variables: { account: b.account, bucket: name, recent: at(now - 2 * day), month: at(now - 30 * day), now: at(now) },
		}),
	});
	const said = (await response.json().catch(() => null)) as { data?: { viewer?: { accounts?: { stored?: any[]; asked?: any[] }[] } }; errors?: { message: string }[] } | null;
	const account = said?.data?.viewer?.accounts?.[0];
	if (!response.ok || said?.errors?.length || !account) {
		throw new Error(`Cloudflare refused saying how much the bucket holds: ${said?.errors?.map((e) => e.message).join("; ") || `it answered ${response.status}`}`);
	}
	const stored = account.stored?.[0]?.max;
	return {
		bytes: Number(stored?.payloadSize ?? 0) + Number(stored?.metadataSize ?? 0),
		requests: (account.asked ?? []).reduce((all: number, group: any) => all + Number(group.sum?.requests ?? 0), 0),
	};
}

/** Take a key back: what holds it is refused from then on. One already gone is gone. */
export async function dropKey(b: Buckets, net: typeof fetch, id: string): Promise<void> {
	const dropped = await call(b, net, "taking the bucket's key back", `tokens/${id}`, "DELETE");
	if (!dropped.ok && dropped.status !== 404) throw Object.assign(new Error(dropped.words), { status: dropped.status });
}

/** Have R2 delete everything in the bucket, which it does within a day or so: a bucket can only be deleted empty. */
export async function emptyBucket(b: Buckets, net: typeof fetch, name: string): Promise<void> {
	const emptied = await call(b, net, "emptying the bucket", `r2/buckets/${name}/lifecycle`, "PUT", {
		rules: [
			{
				id: "subscription ended",
				enabled: true,
				conditions: { prefix: "" },
				deleteObjectsTransition: { condition: { type: "Age", maxAge: 0 } },
				abortMultipartUploadsTransition: { condition: { type: "Age", maxAge: 0 } },
			},
		],
	});
	if (!emptied.ok && emptied.status !== 404) throw Object.assign(new Error(emptied.words), { status: emptied.status });
}

/** Delete the bucket; false while it still holds something. */
export async function dropBucket(b: Buckets, net: typeof fetch, name: string): Promise<boolean> {
	const dropped = await call(b, net, "deleting the bucket", `r2/buckets/${name}`, "DELETE");
	return dropped.ok || dropped.status === 404;
}
