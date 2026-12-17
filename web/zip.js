// Pure client-side ZIP archive builder (STORE method, UTF-8 names, zero dependencies).
// Used for multi-file batch downloads on omacloud.computer without any external CDN.

const textEncoder = new TextEncoder();

const CRC_TABLE = new Uint32Array(256);
for (let i = 0; i < 256; i++) {
	let c = i;
	for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
	CRC_TABLE[i] = c >>> 0;
}

export function crc32(bytes) {
	let crc = 0xffffffff;
	for (let i = 0; i < bytes.length; i++) crc = CRC_TABLE[(crc ^ bytes[i]) & 0xff] ^ (crc >>> 8);
	return (crc ^ 0xffffffff) >>> 0;
}

function dosTime(ms) {
	const d = ms ? new Date(ms) : new Date();
	const year = Math.max(1980, d.getFullYear()) - 1980;
	const time = (d.getHours() << 11) | (d.getMinutes() << 5) | (d.getSeconds() >> 1);
	const date = (year << 9) | ((d.getMonth() + 1) << 5) | d.getDate();
	return { time, date };
}

// Build a valid ZIP archive from `entries: [{ name: string, bytes: Uint8Array, mtime?: number }]`.
// Returns a single Uint8Array suitable for `new Blob([zip], { type: "application/zip" })`.
export function buildZip(entries) {
	const localParts = [];
	const centralParts = [];
	const usedNames = new Set();
	let offset = 0;

	for (const entry of entries) {
		let name = String(entry.name || "file").replace(/^\/+/, "");
		if (usedNames.has(name)) {
			const dot = name.lastIndexOf(".");
			const stem = dot > 0 ? name.slice(0, dot) : name;
			const ext = dot > 0 ? name.slice(dot) : "";
			let n = 2;
			while (usedNames.has(`${stem} (${n})${ext}`)) n++;
			name = `${stem} (${n})${ext}`;
		}
		usedNames.add(name);

		const nameBytes = textEncoder.encode(name);
		const data = entry.bytes instanceof Uint8Array ? entry.bytes : new Uint8Array(entry.bytes);
		const crc = crc32(data);
		const size = data.length;
		const { time, date } = dosTime(entry.mtime);

		const local = new Uint8Array(30 + nameBytes.length);
		const lv = new DataView(local.buffer);
		lv.setUint32(0, 0x04034b50, true);
		lv.setUint16(4, 20, true); // version needed
		lv.setUint16(6, 0x0800, true); // UTF-8 filename flag
		lv.setUint16(8, 0, true); // method: STORE
		lv.setUint16(10, time, true);
		lv.setUint16(12, date, true);
		lv.setUint32(14, crc, true);
		lv.setUint32(18, size, true);
		lv.setUint32(22, size, true);
		lv.setUint16(26, nameBytes.length, true);
		lv.setUint16(28, 0, true);
		local.set(nameBytes, 30);

		const central = new Uint8Array(46 + nameBytes.length);
		const cv = new DataView(central.buffer);
		cv.setUint32(0, 0x02014b50, true);
		cv.setUint16(4, 20, true); // version made by
		cv.setUint16(6, 20, true); // version needed
		cv.setUint16(8, 0x0800, true); // UTF-8 flag
		cv.setUint16(10, 0, true); // method: STORE
		cv.setUint16(12, time, true);
		cv.setUint16(14, date, true);
		cv.setUint32(16, crc, true);
		cv.setUint32(20, size, true);
		cv.setUint32(24, size, true);
		cv.setUint16(28, nameBytes.length, true);
		cv.setUint16(30, 0, true);
		cv.setUint16(32, 0, true);
		cv.setUint16(34, 0, true);
		cv.setUint16(36, 0, true);
		cv.setUint32(38, 0, true);
		cv.setUint32(42, offset, true);
		central.set(nameBytes, 46);

		localParts.push(local, data);
		centralParts.push(central);
		offset += local.length + data.length;
	}

	const centralSize = centralParts.reduce((sum, p) => sum + p.length, 0);
	const eocd = new Uint8Array(22);
	const ev = new DataView(eocd.buffer);
	ev.setUint32(0, 0x06054b50, true);
	ev.setUint16(4, 0, true);
	ev.setUint16(6, 0, true);
	ev.setUint16(8, entries.length, true);
	ev.setUint16(10, entries.length, true);
	ev.setUint32(12, centralSize, true);
	ev.setUint32(16, offset, true);
	ev.setUint16(20, 0, true);

	const out = new Uint8Array(offset + centralSize + eocd.length);
	let pos = 0;
	for (const part of localParts) (out.set(part, pos), (pos += part.length));
	for (const part of centralParts) (out.set(part, pos), (pos += part.length));
	out.set(eocd, pos);
	return out;
}
